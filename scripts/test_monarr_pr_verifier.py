#!/usr/bin/env python3
"""Unit tests for scripts/monarr_pr_verifier.py."""

import gzip
import json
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

    def test_clients_change_schedules_clippy_and_client_suite(self):
        cmds = self._cmds(["crates/monarr-clients/src/qbit_sync.rs"])
        self.assertIn(
            [
                "cargo",
                "clippy",
                "-p",
                "monarr-clients",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
            cmds,
        )
        self.assertIn(
            ["cargo", "test", "-p", "monarr-clients"],
            cmds,
        )

    def test_all_qbit_client_trigger_paths_schedule_client_suite(self):
        trigger_paths = (
            "crates/monarr-clients/src/lib.rs",
            "crates/monarr-metainfo/src/lib.rs",
            "crates/monarr-storage/src/lib.rs",
            "crates/monarr-core/src/lib.rs",
            "Cargo.toml",
            "Cargo.lock",
        )
        expected_test = [
            "cargo",
            "test",
            "-p",
            "monarr-clients",
        ]
        for path in trigger_paths:
            with self.subTest(path=path):
                cmds = self._cmds([path])
                self.assertIn(expected_test, cmds)

    def test_ui_css_change_does_not_schedule_client_suite(self):
        cmds = self._cmds(["crates/monarr-ui/styles/04-views.css"])
        joined = [" ".join(c) for c in cmds]
        self.assertFalse(any("clippy -p monarr-clients" in c for c in joined))
        self.assertFalse(any("test -p monarr-clients" in c for c in joined))

    def test_globe_js_change_triggers_wasm_ui_build(self):
        cmds = self._cmds(["crates/monarr-web/src/ui/globe.js"])
        self.assertIn(["node", "--check", "crates/monarr-web/src/ui/globe.js"], cmds)
        self.assertIn(["bash", "scripts/build_ui_wasm.sh"], cmds)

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

    def test_gate04_fmt_host_ui_deny_gitleaks_xtask_ui_bundle_and_integration(self):
        cmds_ui = self._cmds(["crates/monarr-ui/src/lib.rs", "crates/monarr-ui/Cargo.lock"])
        self.assertIn(["gitleaks", "detect", "--no-banner", "--redact"], cmds_ui)
        self.assertIn(["cargo", "fmt", "--all", "--", "--check"], cmds_ui)
        self.assertIn(
            ["cargo", "fmt", "--manifest-path", "crates/monarr-ui/Cargo.toml", "--", "--check"],
            cmds_ui,
        )
        self.assertIn(["cargo", "test", "--manifest-path", "crates/monarr-ui/Cargo.toml"], cmds_ui)
        self.assertIn(
            ["cargo", "deny", "--offline", "--manifest-path", "crates/monarr-ui/Cargo.toml", "check"],
            cmds_ui,
        )

        cmds_bundle = self._cmds(["crates/monarr-web/build.rs"])
        self.assertIn(["cargo", "test", "-p", "monarr-web", "--lib", "wasm_ui_bundle_and_csp_invariants_hold"], cmds_bundle)
        self.assertIn(["cargo", "test", "-p", "monarr-web", "--tests"], cmds_bundle)

        cmds_bundle_rs = self._cmds(["crates/monarr-web/ui_bundle.rs"])
        self.assertIn(["cargo", "test", "-p", "monarr-web", "--lib", "wasm_ui_bundle_and_csp_invariants_hold"], cmds_bundle_rs)

        cmds_deny = self._cmds(["deny.toml"])
        self.assertIn(["cargo", "deny", "--offline", "check"], cmds_deny)
        self.assertIn(
            ["cargo", "deny", "--offline", "--manifest-path", "crates/monarr-ui/Cargo.toml", "check"],
            cmds_deny,
        )

        cmds_xtask = self._cmds(["bin/xtask/src/bundle.rs"])
        self.assertIn(["cargo", "test", "-p", "xtask"], cmds_xtask)

        cmds_tear = self._cmds(["tools/tear/src/main.rs"])
        self.assertIn(
            ["cargo", "fmt", "--manifest-path", "tools/tear/Cargo.toml", "--", "--check"],
            cmds_tear,
        )


class TestWasmGzipCapWithGlobeJs(unittest.TestCase):
    def _write_assets(self, root_dir, asset_payloads, globe_payload):
        ui_dir = os.path.join(root_dir, "crates", "monarr-web", "src", "ui")
        dist_dir = os.path.join(ui_dir, "dist")
        os.makedirs(dist_dir, exist_ok=True)
        for name, content in asset_payloads.items():
            with open(os.path.join(dist_dir, name), "wb") as fh:
                fh.write(content)
        globe_path = os.path.join(dist_dir, verifier.WASM_GLOBE_ASSET_NAME)
        if globe_payload is not None:
            with open(globe_path, "wb") as fh:
                fh.write(globe_payload)
        return dist_dir, globe_path

    def test_workspace_uses_served_sizes_and_enforces_the_requested_cap(self):
        with tempfile.TemporaryDirectory() as tmp:
            assets = {name: b"stub" for name in verifier.WASM_DIST_ASSET_NAMES}
            dist, _ = self._write_assets(tmp, assets, globe_payload=b"globe")
            source = os.path.join(tmp, verifier._WASM_BUNDLE_SRC)
            os.makedirs(os.path.dirname(source))
            with open(source, "w", encoding="utf-8"):
                pass
            startup_sizes = dict.fromkeys(verifier.WASM_DIST_ASSET_NAMES, 10)
            globe_sizes = {
                verifier.WASM_GLOBE_ASSET_NAME: 5,
                "monarr_globe.js": 7,
                "monarr_globe_bg.wasm": 13,
            }
            report = json.dumps(
                {
                    "gzip_bytes": startup_sizes,
                    "total": 40,
                    "limit": verifier.WASM_UI_GZ_CAP_BYTES,
                    "globe_on_demand": {
                        "gzip_bytes": globe_sizes,
                        "total": 20,
                        "served_total_with_loader": 25,
                        "limit": verifier.WASM_GLOBE_GZ_CAP_BYTES,
                    },
                }
            )
            with mock.patch.object(subprocess, "check_output", return_value=report):
                self.assertEqual(
                    verifier.check_wasm_dist_gzip_cap(dist, 40, globe_limit_bytes=25),
                    (40, startup_sizes),
                )
                with self.assertRaisesRegex(RuntimeError, "WASM UI gzipped bundle 40 B exceeds 39"):
                    verifier.check_wasm_dist_gzip_cap(dist, 39, globe_limit_bytes=25)
                with self.assertRaisesRegex(RuntimeError, "On-demand globe gzipped bundle 25 B exceeds 24"):
                    verifier.check_wasm_dist_gzip_cap(dist, 40, globe_limit_bytes=24)

            # Inline script accepts actual xtask schema and rejects oversized startup/globe.
            for startup_lim, globe_lim, expected_rc in ((40, 25, 0), (39, 25, 1), (40, 24, 1)):
                script = verifier._WASM_CAP_CHECK_PY.replace(
                    f"limit = {verifier.WASM_UI_GZ_CAP_BYTES}", f"limit = {startup_lim}"
                ).replace(
                    f"globe_limit = {verifier.WASM_GLOBE_GZ_CAP_BYTES}", f"globe_limit = {globe_lim}"
                )
                with mock.patch.object(subprocess, "check_output", return_value=report.encode("utf-8")):
                    code = (
                        "import subprocess, sys; "
                        f"subprocess.check_output = lambda *a, **k: {report.encode('utf-8')!r}; "
                        + script
                    )
                    proc = subprocess.run(
                        [sys.executable, "-c", code],
                        cwd=tmp,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, expected_rc, proc.stderr + proc.stdout)
                    self.assertIn("GLOBE_GZ_TOTAL", proc.stdout)

            # Missing globe_on_demand section must fail closed as incomplete.
            legacy_report = json.dumps({"gzip_bytes": startup_sizes})
            with mock.patch.object(subprocess, "check_output", return_value=legacy_report):
                with self.assertRaisesRegex(RuntimeError, "Incomplete WASM bundle report"):
                    verifier.check_wasm_dist_gzip_cap(dist, 40, globe_limit_bytes=25)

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
            self.assertIn(verifier.WASM_GLOBE_ASSET_NAME, breakdown)
            self.assertEqual(breakdown[verifier.WASM_GLOBE_ASSET_NAME], globe_gz)

            # Rejecting when 4 assets alone fit under the limit, but 4 assets + globe.min.js exceed it
            tight_limit = dist_only_total + globe_gz - 1
            self.assertGreater(tight_limit, dist_only_total)
            with self.assertRaises(RuntimeError) as ctx:
                verifier.check_wasm_dist_gzip_cap(dist_dir, limit_bytes=tight_limit)
            self.assertIn(verifier.WASM_GLOBE_ASSET_NAME, str(ctx.exception))

    def test_rejects_when_globe_js_is_missing(self):
        small_assets = {name: b"ok" for name in verifier.WASM_DIST_ASSET_NAMES}
        with tempfile.TemporaryDirectory() as tmp:
            dist_dir, _ = self._write_assets(tmp, small_assets, globe_payload=None)
            with self.assertRaises(RuntimeError) as ctx:
                verifier.check_wasm_dist_gzip_cap(dist_dir, limit_bytes=1_048_576)
            self.assertIn(verifier.WASM_GLOBE_ASSET_NAME, str(ctx.exception))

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
            self.assertIn(verifier.WASM_GLOBE_ASSET_NAME, proc.stdout)

        # Verify inline script fails closed when globe.min.js is absent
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
            self.assertIn(verifier.WASM_GLOBE_ASSET_NAME, proc.stderr)


class TestSubprocessEnvProxyStripping(unittest.TestCase):
    def test_strip_proxies_removes_all_proxy_vars(self):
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
            )
            for var in verifier.PROXY_ENV_VARS:
                self.assertNotIn(var, env)
            self.assertIn("127.0.0.1", env["NO_PROXY"])
            self.assertIn("localhost", env["NO_PROXY"])
            self.assertEqual(env["CARGO_TARGET_DIR"], "/tmp/shared-target")
            self.assertFalse(hasattr(verifier, "_is_chaos_cmd"))
            self.assertFalse(hasattr(verifier, "QBIT_CLIENT_DEFAULT_SEED"))

            env_default = verifier.build_subprocess_env(repo_dir="/tmp/repo", strip_proxies=False)
            self.assertEqual(env_default["HTTP_PROXY"], "http://127.0.0.1:9999")


class TestVerifierHardening(unittest.TestCase):
    def test_detect_pr_changed_files_uses_merge_base_range(self):
        seen_cmds = []

        def fake_run(cmd, cwd=None, timeout=15, env=None, input_text=None):
            seen_cmds.append(cmd)
            if cmd[:3] == ["git", "merge-base", "origin/main"]:
                return 0, "base111\n", ""
            if cmd[:4] == ["git", "diff", "--name-only", "base111..HEAD"]:
                return 0, "crates/monarr-core/src/lib.rs\ncrates/monarr-web/src/ui/globe.js\n", ""
            return 1, "", "unexpected"

        with mock.patch.object(verifier, "run_cmd", side_effect=fake_run):
            files = verifier.detect_pr_changed_files("/tmp/wt")
        self.assertEqual(
            files,
            ["crates/monarr-core/src/lib.rs", "crates/monarr-web/src/ui/globe.js"],
        )
        self.assertIn(["git", "diff", "--name-only", "base111..HEAD"], seen_cmds)

    def test_assistant_curl_script_includes_bearer_auth_and_fails_closed(self):
        script = verifier.build_assistant_curl_script(
            ["/v1/sync-repo", "/v1/reconcile"],
            assistant_token="tok-abc-123",
        )
        self.assertIn("ASSISTANT_AUTH_TOKEN=tok-abc-123", script)
        self.assertIn('Authorization: Bearer $ASSISTANT_AUTH_TOKEN', script)
        self.assertIn("http://127.0.0.1:8788/v1/sync-repo", script)
        self.assertIn("http://127.0.0.1:8788/v1/reconcile", script)

        with mock.patch.object(verifier, "run_cmd", return_value=(0, "ok", "")) as mock_run:
            verifier.call_assistant_over_ssh("nas-host", ["/v1/reconcile"], assistant_token="tok-abc-123")
        cmd_arg = mock_run.call_args[0][0]
        # Token must be sent over stdin (`sh -s`), not in local ssh argv
        self.assertNotIn("tok-abc-123", " ".join(cmd_arg))
        self.assertIn("tok-abc-123", mock_run.call_args[1]["input_text"])

    def test_deploy_monarr_uses_locked_and_guards_rollback_prev_and_health(self):
        with tempfile.TemporaryDirectory() as tmp:
            support_dir = os.path.join(tmp, "build-support")
            os.makedirs(support_dir, exist_ok=True)
            for name in ("zig-cc-x86_64-musl", "zig-ar-x86_64-musl"):
                with open(os.path.join(support_dir, name), "w", encoding="utf-8") as fh:
                    fh.write("#!/bin/sh\n")
            bin_dir = os.path.join(tmp, "target", "x86_64-unknown-linux-musl", "release")
            os.makedirs(bin_dir, exist_ok=True)
            with open(os.path.join(bin_dir, "monarr"), "wb") as fh:
                fh.write(b"ELF")
            sysroot = os.path.join(tmp, "sysroot")
            lld_dir = os.path.join(sysroot, "lib", "rustlib", "aarch64-apple-darwin", "bin")
            os.makedirs(lld_dir, exist_ok=True)
            with open(os.path.join(lld_dir, "rust-lld"), "wb") as fh:
                fh.write(b"LLD")

            cargo_cmds = []
            ssh_scripts = []

            def fake_run(cmd, cwd=None, timeout=600, env=None, input_text=None):
                if cmd == ["rustc", "--print", "sysroot"]:
                    return 0, sysroot, ""
                if cmd == ["rustc", "-vV"]:
                    return 0, "host: aarch64-apple-darwin\n", ""
                if cmd[0] == "cargo":
                    cargo_cmds.append(cmd)
                    return 0, "", ""
                if cmd[0] == "/usr/bin/scp":
                    return 0, "", ""
                if cmd[0] == "/usr/bin/ssh":
                    ssh_scripts.append(cmd[-1])
                    return 0, "", ""
                return 0, "", ""

            with mock.patch.object(verifier, "run_cmd", side_effect=fake_run), \
                 mock.patch.object(verifier, "verify_live_health", return_value=(False, "timeout")), \
                 mock.patch.object(verifier, "verify_rollback_health", return_value=False):
                with self.assertRaises(RuntimeError) as ctx:
                    verifier.deploy_monarr_to_nas(
                        tmp, tmp, "deadbeef123456", "nas-host", "http://127.0.0.1:8787", "tok"
                    )
            self.assertIn("failed health probe", str(ctx.exception))
            self.assertTrue(cargo_cmds and "--locked" in cargo_cmds[0])
            self.assertTrue(any('if [ ! -f "$CDIR/monarr.prev" ]' in s for s in ssh_scripts))


if __name__ == "__main__":
    unittest.main()
