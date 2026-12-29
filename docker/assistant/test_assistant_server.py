#!/usr/bin/env python3
"""Unit tests for Monarr Assistant autonomous research & remediation pipeline."""

import io
import json
import os
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import assistant_server  # noqa: E402


class AssistantAutoRemediateTests(unittest.TestCase):
    def setUp(self):
        self.tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmpdir.cleanup)
        self.cfg_dir = self.tmpdir.name
        self.patches = [
            patch.object(assistant_server, "CONFIG_DIR", self.cfg_dir),
            patch.object(
                assistant_server, "CONFIG_FILE", os.path.join(self.cfg_dir, "config.json")
            ),
            patch.object(
                assistant_server, "SECRETS_FILE", os.path.join(self.cfg_dir, "secrets.json")
            ),
            patch.object(
                assistant_server, "INCIDENTS_FILE", os.path.join(self.cfg_dir, "incidents.json")
            ),
            patch.object(assistant_server, "_INCIDENT_DONE_EVENTS", {}),
            patch.object(assistant_server, "_TRIAGE_QUEUE", queue.Queue(maxsize=16)),
            patch.object(assistant_server, "_WORKER_STARTED", True),
            patch.object(assistant_server, "DEFAULT_TV_ALERTS_ENABLED", False),
            patch.object(assistant_server, "DEFAULT_ALERT_ROUTE_MODE", "webhook"),
            patch.object(assistant_server, "DEFAULT_ALERT_WEBHOOK_URL", ""),
            patch.dict(os.environ, {"ALERT_WEBHOOK_TOKEN": ""}),
        ]
        for p in self.patches:
            p.start()
            self.addCleanup(p.stop)
        assistant_server.invalidate_status_cache()

    def test_parse_research_verdict_variants(self):
        fenced = """Here is my analysis:
```json
{
  "root_cause": "age_hours checked instead of unseeded_hours",
  "severity": "warning",
  "remediation_kind": "code_fix",
  "safe_to_auto_repair": true,
  "confidence": "high",
  "proposed_fix": "Use unseeded_hours >= 9.0",
  "affected_files": ["crates/monarr-guardian/src/lib.rs"],
  "operator_steps": ["Rebuild image"]
}
```"""
        v1 = assistant_server.parse_research_verdict(fenced)
        self.assertEqual(v1["remediation_kind"], "code_fix")
        self.assertTrue(v1["safe_to_auto_repair"])
        self.assertEqual(v1["affected_files"], ["crates/monarr-guardian/src/lib.rs"])

        bare = 'Preface text {"root_cause": "Upstream tracker down", "severity": "benign_noise", "remediation_kind": "no_action", "safe_to_auto_repair": true} trailing'
        v2 = assistant_server.parse_research_verdict(bare)
        self.assertEqual(v2["severity"], "benign_noise")
        self.assertEqual(v2["remediation_kind"], "no_action")
        self.assertFalse(v2["safe_to_auto_repair"])

        prose = "The indexer returned 503 transiently; retry later."
        v3 = assistant_server.parse_research_verdict(prose)
        self.assertEqual(v3["remediation_kind"], "operational_guidance")
        self.assertFalse(v3["safe_to_auto_repair"])
        self.assertIn("503", v3["root_cause"])

    def test_dedupe_cooldown_and_force_override(self):
        code1, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "indexer_down:btn-rpc",
                "severity": "warning",
                "event_type": "indexer_health_changed",
                "title": "Indexer btn-rpc down",
                "summary": "Circuit opened",
                "async_mode": True,
            }
        )
        self.assertEqual(code1, 202)
        self.assertTrue(p1["queued"])
        inc_id = p1["incident"]["id"]

        # Second call with same fingerprint deduplicates while queued/in-cooldown
        code2, p2 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "indexer_down:btn-rpc",
                "severity": "warning",
                "event_type": "indexer_health_changed",
                "title": "Indexer btn-rpc down",
                "async_mode": True,
            }
        )
        self.assertEqual(code2, 200)
        self.assertTrue(p2["deduped"])
        self.assertEqual(p2["incident"]["id"], inc_id)
        self.assertEqual(p2["incident"]["occurrences"], 2)

        # Force=True creates a fresh incident
        code3, p3 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "indexer_down:btn-rpc",
                "severity": "warning",
                "event_type": "indexer_health_changed",
                "title": "Indexer btn-rpc down",
                "force": True,
                "async_mode": True,
            }
        )
        self.assertEqual(code3, 202)
        self.assertNotEqual(p3["incident"]["id"], inc_id)

    def test_process_incident_remediated_needs_auth_and_benign(self):
        assistant_server.handle_update_config({"auto_repair_enabled": True})
        # 1. code_fix + safe_to_auto_repair + ok_sync=True -> remediated
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "guardian:btn_account_alert:btn", "auto_repair": True,
                "severity": "warning",
                "event_type": "guardian_action",
                "title": "BTN heartbeat alert",
                "raw_event": {"action": "btn_account_alert"},
                "async_mode": True,
            }
        )
        id1 = p1["incident"]["id"]
        verdict_json = '{"root_cause":"False positive heartbeat","severity":"warning","remediation_kind":"code_fix","safe_to_auto_repair":true,"confidence":"high","proposed_fix":"Use unseeded_hours","affected_files":["crates/monarr-guardian/src/lib.rs"],"operator_steps":[]}'
        with patch.object(assistant_server, "sync_repo_locked", return_value=(True, "abc123", "")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, verdict_json, "", False, "agy", "gemini-4-hydrogen-medium")), \
             patch.object(assistant_server, "handle_repair", return_value={"ok": True, "changed": True, "branch": "agent/fix-test", "pr_url": "https://github.com/getmonarr/monarr/pull/99", "model": "gemini-4-neon-medium"}) as mock_rep:
            assistant_server._process_incident(id1)
        mock_rep.assert_called_once()
        inc1 = assistant_server._get_incident_copy(id1)
        self.assertEqual(inc1["status"], "pr_open")
        self.assertEqual(inc1["pr_number"], 99)
        self.assertEqual(inc1["repair"]["pr_url"], "https://github.com/getmonarr/monarr/pull/99")

        # 2. code_fix + safe_to_auto_repair + ok_sync=False -> needs_repo_auth (default off -> no TV alert; opt in -> TV alert posted)
        _, p2 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "module_failed:racer", "auto_repair": True,
                "severity": "critical",
                "event_type": "module_state_changed",
                "title": "racer failed",
                "async_mode": True,
            }
        )
        id2 = p2["incident"]["id"]
        with patch.object(assistant_server, "sync_repo_locked", return_value=(False, "", "no gh creds")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, verdict_json, "", False, "agy", "gemini-4-hydrogen-medium")), \
             patch.object(assistant_server, "post_json", return_value=(200, {"ok": True})) as mock_tv_off:
            assistant_server._process_incident(id2)
        inc2 = assistant_server._get_incident_copy(id2)
        self.assertEqual(inc2["status"], "needs_repo_auth")
        self.assertIn("gh auth login", inc2["sync_warning"])
        mock_tv_off.assert_not_called()

        assistant_server.handle_update_config({"tv_alerts_enabled": True})
        with patch.object(assistant_server, "sync_repo_locked", return_value=(False, "", "no gh creds")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, verdict_json, "", False, "agy", "gemini-4-hydrogen-medium")), \
             patch.object(assistant_server, "post_json", return_value=(200, {"ok": True})) as mock_tv:
            assistant_server._process_incident(id2)
        inc2_on = assistant_server._get_incident_copy(id2)
        self.assertEqual(inc2_on["status"], "needs_repo_auth")
        self.assertEqual(inc2_on["tv_alert_id"], f"incident-{id2}")
        mock_tv.assert_called_once()
        assistant_server.handle_update_config({"tv_alerts_enabled": False})

        # 3. no_action -> dismissed_benign
        _, p3 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "retention_blocked:1",
                "severity": "warning",
                "event_type": "retention_evaluated",
                "title": "Retention protected",
                "async_mode": True,
            }
        )
        id3 = p3["incident"]["id"]
        benign_json = '{"root_cause":"Expected HnR safety lock","severity":"benign_noise","remediation_kind":"no_action","safe_to_auto_repair":false,"confidence":"high","proposed_fix":"","affected_files":[],"operator_steps":[]}'
        with patch.object(assistant_server, "sync_repo_locked", return_value=(False, "", "")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, benign_json, "", False, "agy", "gemini-4-hydrogen-medium")):
            assistant_server._process_incident(id3)
        inc3 = assistant_server._get_incident_copy(id3)
        self.assertEqual(inc3["status"], "dismissed_benign")

    def test_dismiss_and_retry_persist(self):
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "integrity:sonarr:1",
                "severity": "warning",
                "event_type": "post_process_completed",
                "title": "Integrity failure",
                "async_mode": True,
            }
        )
        inc_id = p1["incident"]["id"]
        assistant_server._update_incident(inc_id, status="failed", error="boom")

        c_dis, p_dis = assistant_server.handle_dismiss_incident({"incident_id": inc_id})
        self.assertEqual(c_dis, 200)
        self.assertTrue(p_dis["dismissed"])

        _, listed = assistant_server.handle_list_incidents(include_dismissed=False)
        self.assertEqual(len(listed["incidents"]), 0)
        _, listed_all = assistant_server.handle_list_incidents(include_dismissed=True)
        self.assertEqual(len(listed_all["incidents"]), 1)

        c_ret, p_ret = assistant_server.handle_retry_incident({"incident_id": inc_id, "auto_repair": False})
        self.assertEqual(c_ret, 202)
        self.assertEqual(p_ret["incident"]["status"], "queued")
        self.assertFalse(p_ret["incident"]["dismissed"])
        self.assertFalse(p_ret["incident"]["auto_repair"])

    def test_guarded_incident_actions_reject_stale_reviews_without_side_effects(self):
        url = "https://github.com/getmonarr/monarr/pull/42"
        reviewed = {"status": "verified_pass", "pr_number": 42, "head_sha": "sha-current", "pr_url": url}
        item = {
            "id": "inc-1", **reviewed, "tv_alert_id": "alert-1",
            "verification": {"status": "pass", "head_sha": reviewed["head_sha"]},
        }
        with assistant_server._INCIDENTS_LOCK:
            assistant_server._save_incidents_locked([item])

        with patch.object(assistant_server, "run_cmd", return_value=(0, "", "")) as cmd, \
             patch.object(assistant_server, "_clear_incident_tv_alerts") as clear, \
             patch.object(assistant_server, "_enqueue_incident_id", return_value=True) as enqueue:
            for expected, status in (
                (None, 400),
                ({"status": "verified_pass"}, 400),
                (dict(reviewed, pr_number=True), 400),
                (dict(reviewed, pr_number=42.0), 400),
                (dict(reviewed, head_sha=None), 400),
                (dict(reviewed, pr_url=None), 400),
                (dict(reviewed, status="verified_fail"), 409),
                (dict(reviewed, pr_number=41), 409),
                (dict(reviewed, head_sha="sha-old"), 409),
                (dict(reviewed, pr_url=url.replace("getmonarr", "other")), 409),
            ):
                with self.subTest(expected=expected):
                    req = {"id": item["id"], "expected": expected, "head_sha": reviewed["head_sha"]}
                    self.assertEqual(assistant_server.handle_retry_incident(req)[0], status)
                    self.assertEqual(assistant_server.handle_dismiss_incident(req)[0], status)
                    self.assertEqual(assistant_server.handle_incident_merge(item["id"], req)[0], status)
            self.assertEqual(assistant_server.handle_dismiss_incident({"all": True, "expected": reviewed})[0], 400)
            without_url = dict(reviewed)
            without_url.pop("pr_url")
            req = {"id": item["id"], "expected": without_url, "head_sha": reviewed["head_sha"]}
            self.assertEqual(assistant_server.handle_retry_incident(req)[0], 409)
            self.assertEqual(assistant_server.handle_incident_merge(item["id"], req)[0], 409)
            self.assertEqual(assistant_server._get_incident_copy(item["id"]), item)
            cmd.assert_not_called()
            clear.assert_not_called()
            enqueue.assert_not_called()

            live = {"url": url, "number": 42, "state": "OPEN", "headRefOid": "sha-current"}
            cmd.return_value = (0, json.dumps(live), "")
            code, result = assistant_server.handle_retry_incident({"id": "inc-1", "expected": reviewed})
            self.assertEqual(code, 202)
            self.assertEqual(result["closed_pr"], 42)
            self.assertEqual(cmd.call_args.args[0][:4], ["gh", "pr", "close", url])
            enqueue.assert_called_once_with("inc-1")
            empty = {"status": "queued", "pr_number": 0, "head_sha": ""}
            req = {"id": "inc-1", "expected": empty}
            self.assertEqual(assistant_server.handle_dismiss_incident(req)[0], 200)
            self.assertEqual(assistant_server.handle_dismiss_incident(req)[0], 409)

    def test_guarded_pr_actions_reject_live_drift_and_unconfirmed_close(self):
        url = "https://github.com/getmonarr/monarr/pull/42"
        reviewed = {"status": "verified_pass", "pr_number": 42, "head_sha": "sha-current", "pr_url": url}
        req = {"id": "inc-1", "head_sha": "sha-current", "expected": reviewed}
        item = {
            "id": "inc-1", **reviewed, "tv_alert_id": "alert-1",
            "verification": {"status": "pass", "head_sha": "sha-current"},
        }
        with assistant_server._INCIDENTS_LOCK:
            assistant_server._save_incidents_locked([item])
        live = {"url": url, "number": 42, "state": "OPEN", "headRefOid": "sha-current"}
        with patch.object(assistant_server, "run_cmd") as cmd, \
             patch.object(assistant_server, "_clear_incident_tv_alerts") as clear, \
             patch.object(assistant_server, "_enqueue_incident_id") as enqueue:
            for drift in (
                {"url": url.replace("getmonarr", "other")},
                {"number": 43},
                {"headRefOid": "sha-new"},
                {"state": "CLOSED"},
            ):
                with self.subTest(drift=drift):
                    cmd.return_value = (0, json.dumps({**live, **drift}), "")
                    self.assertEqual(assistant_server.handle_retry_incident(req)[0], 412)
                    self.assertEqual(assistant_server.handle_incident_merge("inc-1", req)[0], 412)
            self.assertTrue(all(call.args[0][:3] == ["gh", "pr", "view"] for call in cmd.call_args_list))
            cmd.side_effect = [(0, json.dumps(live), ""), (1, "", "close failed")]
            code, result = assistant_server.handle_retry_incident(req)
            self.assertEqual(code, 502)
            self.assertFalse(result["queued"])
            self.assertEqual(assistant_server._get_incident_copy("inc-1"), item)
            clear.assert_not_called()
            enqueue.assert_not_called()

            cmd.side_effect = [(0, json.dumps(live), ""), (0, "Closed", "")]
            enqueue.return_value = False
            code, result = assistant_server.handle_retry_incident(req)
            self.assertEqual(code, 429)
            self.assertEqual(result["closed_pr"], 42)
            self.assertFalse(result["queued"])

    def test_guarded_merge_rechecks_incident_around_github_calls(self):
        url = "https://github.com/getmonarr/monarr/pull/42"
        reviewed = {"status": "verified_pass", "pr_number": 42, "head_sha": "sha-reviewed", "pr_url": url}
        req = {"head_sha": reviewed["head_sha"], "expected": reviewed}
        item = {
            "id": "inc-1", **reviewed,
            "verification": {"status": "pass", "head_sha": reviewed["head_sha"]},
        }

        def fake_gh(cmd, **kwargs):
            if "mergeCommit,mergedAt" in cmd:
                self.assertEqual(cmd[3], url)
                if change_during == "pending":
                    return 0, '{"mergedAt":null,"mergeCommit":null}', ""
                return 0, '{"mergeCommit":{"oid":"merged-sha"}}', ""
            if cmd[2] == "merge":
                self.assertEqual(cmd[3], url)
                self.assertEqual(cmd[cmd.index("--match-head-commit") + 1], "sha-reviewed")
            if cmd[2] == change_during:
                assistant_server._update_incident("inc-1", pr_number=43, tv_alert_id="new-alert")
            return 0, json.dumps({"state": "OPEN", "headRefOid": "sha-reviewed", "url": url, "number": 42}), ""

        for change_during, status in (("view", 409), ("merge", 200), ("pending", 502)):
            with self.subTest(change_during=change_during), \
                 patch.object(assistant_server, "REPO_DIR", self.cfg_dir), \
                 patch.object(assistant_server, "run_cmd", side_effect=fake_gh) as cmd, \
                 patch.object(assistant_server, "_clear_incident_tv_alerts") as clear:
                with assistant_server._INCIDENTS_LOCK:
                    assistant_server._save_incidents_locked([item])
                code, payload = assistant_server.handle_incident_merge("inc-1", req)
                self.assertEqual(code, status)
                if change_during == "view":
                    self.assertEqual(cmd.call_count, 1)
                elif change_during == "pending":
                    self.assertFalse(payload["ok"])
                    self.assertNotIn("merged", payload)
                else:
                    self.assertTrue(payload["merged"])
                    self.assertEqual(payload["pr_number"], 42)
                replacement = assistant_server._get_incident_copy("inc-1")
                self.assertEqual(replacement["pr_number"], 42 if change_during == "pending" else 43)
                self.assertEqual(replacement["status"], "verified_pass")
                clear.assert_not_called()

    def test_sync_compat_mode_waits_and_returns_flat_schema(self):
        assistant_server.handle_update_config({"auto_repair_enabled": True})
        verdict_json = '{"root_cause":"UI null deref","severity":"warning","remediation_kind":"code_fix","safe_to_auto_repair":true,"confidence":"high","proposed_fix":"Guard null","affected_files":["crates/monarr-web/src/ui/app.js"],"operator_steps":[]}'

        def fake_enqueue(inc_id):
            def run():
                with patch.object(assistant_server, "sync_repo_locked", return_value=(True, "abc123", "")), \
                     patch.object(assistant_server, "run_backend_prompt", return_value=(True, verdict_json, "", False, "agy", "gemini-4-hydrogen-medium")), \
                     patch.object(assistant_server, "handle_repair", return_value={"ok": True, "changed": True, "branch": "agent/fix-sync", "pr_url": "https://github.com/getmonarr/monarr/pull/100", "diff_stat": "1 file changed", "summary": "Fixed null deref", "model": "gemini-4-neon-medium"}):
                    assistant_server._process_incident(inc_id)
            threading.Thread(target=run, daemon=True).start()
            return True

        with patch.object(assistant_server, "_enqueue_incident_id", side_effect=fake_enqueue):
            code, payload = assistant_server.handle_auto_remediate(
                {
                    "fingerprint": "ui-null-1", "auto_repair": True,
                    "severity": "error",
                    "source": "browser",
                    "route_or_tab": "rules",
                    "message": "TypeError: Cannot read properties of null",
                    "wait_secs": 5,
                }
            )
        self.assertEqual(code, 200)
        self.assertTrue(payload["ok"])
        self.assertEqual(payload["stage"], "pr_ready")
        self.assertEqual(payload["root_cause"], "UI null deref")
        self.assertEqual(payload["branch"], "agent/fix-sync")
        self.assertEqual(payload["pr_url"], "https://github.com/getmonarr/monarr/pull/100")

    def test_no_implicit_repair_or_raw_agy(self):
        self.assertFalse(assistant_server.load_config()["auto_repair_enabled"])
        _, data = assistant_server.handle_auto_remediate({"fingerprint": "test", "title": "test", "async_mode": True})
        self.assertFalse(data["incident"]["auto_repair"])
        with patch.object(assistant_server, "find_bin", return_value="/usr/local/bin/agy"):
            self.assertIsNone(assistant_server.find_agy_bin())
        self.assertEqual(assistant_server.handle_auth_start()[0], 409)
        self.assertEqual(assistant_server.handle_auth_submit({})[0], 409)

    def test_guard_breaker_wins_over_rate_limit(self):
        with patch.object(assistant_server, "_AGY_AUTH_COOLDOWN_UNTIL", 0.0), \
             patch.object(assistant_server, "find_bin", return_value="/usr/local/bin/agy-guard"), \
             patch.object(assistant_server, "run_cmd", return_value=(1, "", "AGY_AUTH_BREAKER_OPEN 429 RESOURCE_EXHAUSTED")) as run:
            result = assistant_server.run_backend_prompt("test")
        self.assertTrue(result[3])
        run.assert_called_once()

    def test_guard_blocks_aliases_in_other_backend_overrides_and_path(self):
        with patch.dict(os.environ, {"CLAUDE_BIN": "/tools/claude"}), \
             patch.object(os.path, "isfile", return_value=True), \
             patch.object(os, "access", return_value=True), \
             patch.object(os.path, "realpath", return_value="/tools/agy"), \
             patch.object(assistant_server, "build_env", return_value={"PATH": "/tools"}), \
             patch.object(assistant_server.shutil, "which", return_value="/tools/alias"):
            self.assertIsNone(assistant_server.find_bin("claude", "CLAUDE_BIN"))
            self.assertIsNone(assistant_server.find_agy_bin())
            with self.assertRaises(PermissionError):
                assistant_server._command_env(["alias"])

    def test_guard_failed_version_probe_suspends_health_polling_until_prompt_succeeds(self):
        assistant_server.save_config({"backend": "agy", "agy_authenticated": True})
        guard = "/usr/local/bin/agy-guard"
        with patch.object(assistant_server, "_AGY_AUTH_COOLDOWN_UNTIL", 0.0), \
             patch.object(assistant_server, "find_agy_bin", return_value=guard), \
             patch.object(assistant_server, "find_bin", return_value=None), \
             patch.object(assistant_server, "probe_ollama", return_value=(False, [], False)), \
             patch.object(assistant_server, "run_cmd", side_effect=[
                 (78, "", "429"), (0, "answer", ""), (0, "v1", ""),
             ]) as run:
            _, first = assistant_server.get_backends_snapshot()
            self.assertFalse(first["agy"]["authenticated"])
            self.assertFalse(first["agy"]["installable"])
            self.assertEqual(first["agy"]["auth_kind"], "managed")
            self.assertTrue(assistant_server.run_backend_prompt("blocked")[3])
            assistant_server._AGY_AUTH_COOLDOWN_UNTIL = 0.0
            assistant_server.invalidate_status_cache()
            assistant_server.get_backends_snapshot()
            run.assert_called_once_with([guard, "--version"], timeout=5)
            self.assertTrue(assistant_server.run_backend_prompt("fresh")[0])
            _, refreshed = assistant_server.get_backends_snapshot()
            self.assertEqual(refreshed["agy"]["version"], "v1")
            self.assertTrue(refreshed["agy"]["authenticated"])
            self.assertEqual(run.call_count, 3)

    def test_guard_marker_precedes_success_redaction_and_timeout(self):
        guard = "/usr/local/bin/agy-guard"
        for response in [
            subprocess.CompletedProcess([guard], 0, "token=AGY_AUTH_BREAKER_OPEN", ""),
            subprocess.TimeoutExpired([guard], 5, output=b"429", stderr=b"AGY_AUTH_BREAKER_OPEN"),
        ]:
            with self.subTest(response=type(response).__name__), \
                 patch.object(assistant_server, "_AGY_AUTH_COOLDOWN_UNTIL", 0.0), \
                 patch.object(assistant_server, "find_agy_bin", return_value=guard), \
                 patch.object(assistant_server, "build_env", return_value={"PATH": "/tools"}), \
                 patch.object(assistant_server.shutil, "which", return_value=guard), \
                 patch.object(subprocess, "run", side_effect=[response]) as launch:
                ok, out, err, auth, _, _ = assistant_server.run_backend_prompt("test")
                self.assertFalse(ok)
                self.assertTrue(auth)
                self.assertEqual(out, "")
                self.assertEqual(err, "AGY_AUTH_BREAKER_OPEN")
                launch.assert_called_once()
                self.assertEqual(launch.call_args.args[0][0], guard)

    def test_agy_repair_mode_enables_headless_permissions(self):
        cmds = []

        def fake_run(cmd, cwd=None, timeout=90):
            cmds.append(cmd)
            return 0, "ok", ""

        with patch.object(assistant_server, "find_bin", return_value="/usr/local/bin/agy-guard"), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_run):
            ok_s, _, _, _, _, _ = assistant_server.run_backend_prompt("irc", mode="summarize")
            ok_d, _, _, _, _, _ = assistant_server.run_backend_prompt("diag", mode="diagnose")
            ok_r, _, _, _, _, _ = assistant_server.run_backend_prompt("fix", mode="repair")

        self.assertTrue(ok_s)
        self.assertTrue(ok_d)
        self.assertTrue(ok_r)
        self.assertNotIn("--dangerously-skip-permissions", cmds[0])
        self.assertIn("plan", cmds[1])
        self.assertIn("--dangerously-skip-permissions", cmds[1])
        self.assertIn("--dangerously-skip-permissions", cmds[2])
        self.assertIn("accept-edits", cmds[2])

    def test_ignore_local_agy_token_and_auth_cooldown_on_78(self):
        fake_home = os.path.join(self.cfg_dir, "home")
        tok_dir = os.path.join(fake_home, ".gemini", "antigravity-cli")
        os.makedirs(tok_dir, exist_ok=True)
        with open(os.path.join(tok_dir, "antigravity-oauth-token"), "w", encoding="utf-8") as fh:
            fh.write('{"token":{"access_token":"x","refresh_token":"y","expiry":"2030-01-01T00:00:00Z"},"id_token_email":"a@b.com"}')

        with patch.object(assistant_server, "HOME_DIR", fake_home):
            self.assertIsNone(assistant_server.detect_agy_credentials_present({}))

        calls = []

        def fail_78(cmd, cwd=None, timeout=90):
            calls.append(cmd)
            return 78, "", "AGY_AUTH_BREAKER_OPEN"

        with patch.object(assistant_server, "_AGY_AUTH_COOLDOWN_UNTIL", 0.0), \
             patch.object(assistant_server, "find_bin", return_value="/usr/local/bin/agy-guard"), \
             patch.object(assistant_server, "run_cmd", side_effect=fail_78):
            ok1, _, _, auth1, _, _ = assistant_server.run_backend_prompt("diag", mode="diagnose")
            ok2, _, err2, auth2, _, _ = assistant_server.run_backend_prompt("diag", mode="diagnose")

        self.assertFalse(ok1)
        self.assertTrue(auth1)
        self.assertFalse(ok2)
        self.assertTrue(auth2)
        self.assertIn("AGY_AUTH_BREAKER_OPEN", err2)
        self.assertEqual(len(calls), 1)

    def test_startup_zombie_sweep_and_blast_radius(self):
        with assistant_server._INCIDENTS_LOCK:
            assistant_server._save_incidents_locked(
                [
                    {"id": "inc-z1", "status": "researching", "error": None},
                    {"id": "inc-z2", "status": "remediating", "error": None},
                    {"id": "inc-ok", "status": "pr_open", "error": None},
                ]
            )
        changed = assistant_server.sweep_zombie_incidents_on_startup()
        self.assertTrue(changed)
        z1 = assistant_server._get_incident_copy("inc-z1")
        z2 = assistant_server._get_incident_copy("inc-z2")
        ok = assistant_server._get_incident_copy("inc-ok")
        self.assertEqual(z1["status"], "failed")
        self.assertEqual(z1["error"], "interrupted_by_restart")
        self.assertEqual(z2["status"], "failed")
        self.assertEqual(ok["status"], "pr_open")

        self.assertEqual(assistant_server.classify_blast_radius(["README.md"]), "low")
        self.assertEqual(assistant_server.classify_blast_radius(["crates/monarr-indexers/src/btn_rpc.rs"]), "medium")
        self.assertEqual(assistant_server.classify_blast_radius(["crates/monarr-clients/src/qbit_sync.rs"]), "high")

    def test_stale_verification_cannot_restore_old_head_or_reopen_report(self):
        inc_id = self._create_incident("checks:late")
        with patch.object(assistant_server, "handle_incident_merge") as merge:
            for status in ("queued", "researching", "remediating", "pr_closed", "pr_merged", "deployed"):
                with self.subTest(status=status):
                    before = assistant_server._update_incident(inc_id, status=status)
                    code, _ = assistant_server.handle_incident_verification(
                        inc_id, {"status": "pass", "head_sha": "old-head", "auto_merge": True}
                    )
                    self.assertEqual(code, 409)
                    self.assertEqual(assistant_server._get_incident_copy(inc_id), before)
            merge.assert_not_called()

        # A legacy repair can still learn its first head from the verifier.
        assistant_server._update_incident(inc_id, status="remediated", pr_number=43)
        code, result = assistant_server.handle_incident_verification(
            inc_id, {"status": "running", "head_sha": "new-head"}
        )
        self.assertEqual(code, 200)
        self.assertEqual(result["incident"]["head_sha"], "new-head")

    def test_verification_sha_check_and_fail_closed_merge(self):
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "bt:stall",
                "severity": "warning",
                "event_type": "monarr-web",
                "title": "Slow control",
                "async_mode": True,
            }
        )
        inc_id = p1["incident"]["id"]
        assistant_server._update_incident(
            inc_id,
            status="pr_open",
            pr_number=42,
            pr_url="https://github.com/getmonarr/monarr/pull/42",
            head_sha="sha-111",
            changed_files=["crates/monarr-clients/src/qbit_sync.rs"],
            blast_radius="high",
        )

        # Unverified merge must fail closed with 412
        c_unv, _ = assistant_server.handle_incident_merge(inc_id, {"head_sha": "sha-111"})
        self.assertEqual(c_unv, 412)

        # SHA mismatch on verification returns 409
        c_bad_sha, _ = assistant_server.handle_incident_verification(
            inc_id, {"head_sha": "sha-other", "status": "pass"}
        )
        self.assertEqual(c_bad_sha, 409)

        # Pass verification for sha-111
        c_ok_ver, ver_body = assistant_server.handle_incident_verification(
            inc_id,
            {
                "head_sha": "sha-111",
                "status": "pass",
                "runner": "mac-verifier",
                "summary": "cargo test -p monarr-clients passed",
                "tests_run": ["cargo test -p monarr-clients"],
            },
        )
        self.assertEqual(c_ok_ver, 200)
        self.assertEqual(ver_body["incident"]["status"], "verified_pass")

        # High blast-radius requires exact confirm_phrase
        c_phrase, _ = assistant_server.handle_incident_merge(inc_id, {"head_sha": "sha-111"})
        self.assertEqual(c_phrase, 400)

        # Live PR SHA drift returns 412
        with patch.object(
            assistant_server,
            "run_cmd",
            return_value=(0, '{"state":"OPEN","headRefOid":"sha-222","mergeable":"MERGEABLE"}', ""),
        ):
            c_drift, _ = assistant_server.handle_incident_merge(
                inc_id, {"head_sha": "sha-111", "confirm_phrase": "merge #42"}
            )
            self.assertEqual(c_drift, 412)

        # Verified + matching SHA + phrase succeeds via --squash --match-head-commit --delete-branch
        cmds = []

        def fake_gh(cmd, cwd=None, timeout=45):
            cmds.append(cmd)
            if cmd[:3] == ["gh", "pr", "view"] and "state,headRefOid,mergeable" in cmd:
                return 0, '{"state":"OPEN","headRefOid":"sha-111","mergeable":"MERGEABLE"}', ""
            if cmd[:3] == ["gh", "pr", "merge"]:
                return 0, "Merged", ""
            if cmd[:3] == ["gh", "pr", "view"]:
                return 0, '{"mergeCommit":{"oid":"merge-999"},"mergedAt":"2026-12-03T23:10:00Z"}', ""
            return 0, "", ""

        with patch.object(assistant_server, "run_cmd", side_effect=fake_gh):
            c_merged, body_merged = assistant_server.handle_incident_merge(
                inc_id, {"head_sha": "sha-111", "confirm_phrase": "merge #42"}
            )
        self.assertEqual(c_merged, 200)
        self.assertTrue(body_merged["merged"])
        self.assertFalse(body_merged["deployed"])
        self.assertEqual(body_merged["incident"]["status"], "pr_merged")
        self.assertEqual(body_merged["merge_commit_sha"], "merge-999")
        merge_cmd = next(c for c in cmds if c[:3] == ["gh", "pr", "merge"])
        self.assertIn("--squash", merge_cmd)
        self.assertIn("--match-head-commit", merge_cmd)
        self.assertIn("sha-111", merge_cmd)
        self.assertIn("--delete-branch", merge_cmd)

    def test_recovery_resolve_and_retry_supersedes_open_pr(self):
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "indexer_down:btn-rpc",
                "severity": "warning",
                "event_type": "indexer_health_changed",
                "title": "Indexer btn-rpc down",
                "async_mode": True,
            }
        )
        inc_id = p1["incident"]["id"]
        assistant_server._update_incident(inc_id, status="diagnosed")
        c_res, res_body = assistant_server.handle_resolve_incident(
            {"fingerprint": "indexer_down:btn-rpc", "resolution_reason": "Indexer recovered"}
        )
        self.assertEqual(c_res, 200)
        self.assertEqual(res_body["resolved_count"], 1)
        self.assertEqual(assistant_server._get_incident_copy(inc_id)["status"], "resolved")

        # Retry on pr_open supersedes and closes stale PR before queueing
        assistant_server._update_incident(
            inc_id,
            status="pr_open",
            pr_number=77,
            pr_url="https://github.com/getmonarr/monarr/pull/77",
            head_sha="sha-old",
        )
        closed_cmds = []

        def fake_close(cmd, cwd=None, timeout=20):
            closed_cmds.append(cmd)
            return 0, "Closed", ""

        with patch.object(assistant_server, "run_cmd", side_effect=fake_close):
            c_ret, ret_body = assistant_server.handle_retry_incident({"incident_id": inc_id})
        self.assertEqual(c_ret, 202)
        self.assertTrue(any(c[:4] == ["gh", "pr", "close", "77"] for c in closed_cmds))
        self.assertEqual(len(ret_body["incident"]["superseded_prs"]), 1)
        self.assertIsNone(ret_body["incident"]["pr_number"])

    def test_auto_merge_waits_for_github_confirmation(self):
        inc_id = self._create_incident(
            "merge:pending", status="pr_open", pr_number=88, head_sha="sha-88", tv_alert_id="alert-88"
        )
        cfg = assistant_server.load_config()
        cfg["auto_merge_enabled"] = True
        assistant_server.save_config(cfg)
        replies = [
            (0, '{"state":"OPEN","headRefOid":"sha-88"}', ""),
            (0, "Queued for merge", ""),
            (0, '{"mergedAt":null,"mergeCommit":null}', ""),
        ]
        with patch.object(assistant_server, "run_cmd", side_effect=replies), \
             patch.object(assistant_server, "_clear_incident_tv_alerts") as clear, \
             patch.object(assistant_server, "sync_repo_locked") as sync:
            code, result = assistant_server.handle_incident_verification(
                inc_id, {"status": "pass", "head_sha": "sha-88", "auto_merge": True}
            )
        self.assertEqual(code, 200)
        self.assertEqual(result["auto_merge"]["status_code"], 502)
        self.assertNotIn("merged", result["auto_merge"])
        self.assertEqual(assistant_server._get_incident_copy(inc_id)["status"], "verified_pass")
        clear.assert_not_called()
        sync.assert_not_called()

    def test_zero_hil_auto_merge_on_verified_pass_syncs_repo(self):
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "runtime:auto-merge-test",
                "severity": "error",
                "event_type": "tracing_error",
                "title": "Background task error",
                "async_mode": True,
            }
        )
        inc_id = p1["incident"]["id"]
        assistant_server._update_incident(
            inc_id,
            status="pr_open",
            pr_number=88,
            pr_url="https://github.com/getmonarr/monarr/pull/88",
            head_sha="sha-auto-88",
            changed_files=["crates/monarr-ui/src/views/overview.rs"],
            blast_radius="medium",
        )

        fake_repo = os.path.join(self.cfg_dir, "repo")
        os.makedirs(os.path.join(fake_repo, ".git"), exist_ok=True)
        sync_calls = []

        def fake_gh(cmd, cwd=None, timeout=45):
            if cmd[:3] == ["gh", "pr", "view"] and "state,headRefOid,mergeable" in cmd:
                return 0, '{"state":"OPEN","headRefOid":"sha-auto-88","mergeable":"MERGEABLE"}', ""
            if cmd[:3] == ["gh", "pr", "merge"]:
                return 0, "Merged", ""
            if cmd[:3] == ["gh", "pr", "view"]:
                return 0, '{"mergeCommit":{"oid":"merge-auto-88"},"mergedAt":"2026-12-04T02:30:00Z"}', ""
            return 0, "", ""

        def fake_sync():
            sync_calls.append(True)
            return True, "merge-auto-8", ""

        # Enable auto_merge_enabled in config; zero-HIL auto-merge works for low/medium blast radius.
        cfg = assistant_server.load_config()
        cfg["auto_merge_enabled"] = True
        assistant_server.save_config(cfg)

        with patch.object(assistant_server, "REPO_DIR", fake_repo), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_gh), \
             patch.object(assistant_server, "sync_repo_locked", side_effect=fake_sync):
            c_ver, body = assistant_server.handle_incident_verification(
                inc_id,
                {
                    "head_sha": "sha-auto-88",
                    "status": "pass",
                    "auto_merge": True,
                    "runner": "mac-verifier",
                    "summary": "All checks passed",
                    "tests_run": ["cargo test -p monarr-clients"],
                },
            )
        self.assertEqual(c_ver, 200)
        self.assertEqual(body["incident"]["status"], "pr_merged")
        self.assertTrue(body["auto_merge"]["merged"])
        self.assertTrue(body["auto_merge"]["repo_synced"])
        self.assertEqual(body["auto_merge"]["repo_head"], "merge-auto-8")
        self.assertEqual(len(sync_calls), 1)

    def test_disabled_auto_merge_still_allows_reviewed_manual_merge(self):
        reviewed = {
            "status": "verified_pass", "head_sha": "sha-90", "pr_number": 90,
            "pr_url": "https://github.com/getmonarr/monarr/pull/90",
        }
        inc_id = self._create_incident(
            "merge:permission", **reviewed, verification={"status": "pass", "head_sha": "sha-90"}
        )
        auto = {"head_sha": "sha-90", "auto_merge": True}
        live = {"state": "OPEN", "headRefOid": "sha-90", "number": 90, "url": reviewed["pr_url"]}

        def disable_during_lookup(*args, **kwargs):
            assistant_server.save_config({"auto_merge_enabled": False})
            return 0, json.dumps(live), ""

        with patch.object(assistant_server, "REPO_DIR", self.cfg_dir), \
             patch.object(assistant_server, "run_cmd") as cmd, \
             patch.object(assistant_server, "config_payload", return_value={}):
            assistant_server.save_config({"auto_merge_enabled": False})
            self.assertEqual(assistant_server.handle_incident_merge(inc_id, auto)[0], 403)
            for value in ("false", "true", 1, None):
                with self.subTest(value=value):
                    setting = {"auto_merge_enabled": value}
                    self.assertEqual(assistant_server.handle_update_config(setting)[0], 400)
                    assistant_server.save_config(setting)
                    self.assertIs(assistant_server.load_config()["auto_merge_enabled"], False)
                    request = dict(auto, auto_merge=value)
                    self.assertEqual(assistant_server.handle_incident_merge(inc_id, request)[0], 400)
                    request["status"] = "pass"
                    self.assertEqual(assistant_server.handle_incident_verification(inc_id, request)[0], 400)
            cmd.assert_not_called()

            assistant_server.save_config({"auto_merge_enabled": True})
            cmd.side_effect = disable_during_lookup
            self.assertEqual(assistant_server.handle_incident_merge(inc_id, auto)[0], 403)
            self.assertEqual(cmd.call_count, 1)

            cmd.side_effect = [
                (0, json.dumps(live), ""), (0, "Merged", ""),
                (0, '{"mergeCommit":{"oid":"merged-90"},"mergedAt":"2026-12-06T12:00:00Z"}', ""),
            ]
            code, result = assistant_server.handle_incident_merge(
                inc_id, {"head_sha": "sha-90", "expected": reviewed}
            )
            self.assertEqual(code, 200)
            self.assertTrue(result["merged"])
            self.assertFalse(result["auto_merge"])

    def test_auto_merge_config_gate_blocks_forced_req_auto(self):
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "runtime:auto-merge-blocked",
                "severity": "error",
                "event_type": "tracing_error",
                "title": "Blocked merge test",
                "async_mode": True,
            }
        )
        inc_id = p1["incident"]["id"]
        assistant_server._update_incident(
            inc_id,
            status="pr_open",
            pr_number=89,
            pr_url="https://github.com/getmonarr/monarr/pull/89",
            head_sha="sha-auto-89",
            changed_files=["crates/monarr-clients/src/qbit_sync.rs"],
            blast_radius="high",
        )
        cfg = assistant_server.load_config()
        cfg["auto_merge_enabled"] = False
        assistant_server.save_config(cfg)

        c_ver, body = assistant_server.handle_incident_verification(
            inc_id,
            {
                "head_sha": "sha-auto-89",
                "status": "pass",
                "auto_merge": True,
                "runner": "mac-verifier",
                "summary": "Passed",
            },
        )
        self.assertEqual(c_ver, 200)
        self.assertEqual(body["incident"]["status"], "verified_pass")
        self.assertNotIn("auto_merge", body)

        # Direct /merge with auto_merge=True while disabled cannot bypass high-blast confirm_phrase
        c_m, _ = assistant_server.handle_incident_merge(
            inc_id, {"head_sha": "sha-auto-89", "auto_merge": True}
        )
        self.assertEqual(c_m, 400)

    def test_health_and_config_30s_cache_and_invalidation(self):
        probe_calls = []
        run_calls = []

        def fake_probe(url):
            probe_calls.append(url)
            return False, [], False

        def fake_run(cmd, cwd=None, timeout=60, extra_env=None):
            run_calls.append(cmd)
            if cmd and os.path.basename(cmd[0]) == "gh":
                return 0, "logged in", ""
            if cmd and "--version" in cmd:
                return 0, "1.0.0", ""
            return 0, "abc1234", ""

        with patch.object(assistant_server.time, "monotonic", return_value=1.0), \
             patch.object(assistant_server, "find_agy_bin", return_value="/usr/local/bin/agy-guard"), \
             patch.object(assistant_server, "find_bin", side_effect=lambda name, env=None: f"/usr/bin/{name}"), \
             patch.object(assistant_server, "probe_ollama", side_effect=fake_probe), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_run):
            h1 = assistant_server.health_payload()
            h2 = assistant_server.health_payload()
            c1 = assistant_server.config_payload()
            self.assertTrue(h1["gh_authenticated"])
            self.assertEqual(h1["service"], "monarr-assistant")
            self.assertEqual(h2["gh_authenticated"], True)
            self.assertEqual(c1["ok"], True)
            # Only 1 cold probe despite 3 calls (health x2 + config x1)
            self.assertEqual(len(probe_calls), 1)
            gh_count_before = sum(
                1 for c in run_calls if c and os.path.basename(c[0]) == "gh"
            )
            self.assertEqual(gh_count_before, 1)

            # Updating config invalidates the cache immediately
            assistant_server.handle_update_config({"backend": "claude"})
            self.assertEqual(len(probe_calls), 2)
            assistant_server.health_payload()
            gh_count_after = sum(
                1 for c in run_calls if c and os.path.basename(c[0]) == "gh"
            )
            self.assertEqual(gh_count_after, 2)

            # Expiry after 30s triggers refresh
            with patch.object(assistant_server, "STATUS_CACHE_TTL_SECS", 0.0):
                assistant_server.health_payload()
                self.assertEqual(len(probe_calls), 3)

    def test_redact_text_and_untrusted_prompt_fencing(self):
        sample = (
            "err Authorization: Bearer my_secret_bearer_token_999 "
            "ghp_1234567890abcdef123456 "
            "github_pat_11ABCDEF1234567890_xyz "
            "https://trk.org/dl?id=1&apikey=ak999&passkey=pk999&authkey=au999&token=tk999&ok=1"
        )
        redacted = assistant_server.redact_text(sample)
        for secret in (
            "my_secret_bearer_token_999",
            "ghp_1234567890abcdef123456",
            "github_pat_11ABCDEF1234567890_xyz",
            "ak999",
            "pk999",
            "au999",
            "tk999",
        ):
            self.assertNotIn(secret, redacted)
        self.assertIn("&ok=1", redacted)

        prompt = assistant_server.build_auto_research_prompt(
            {
                "id": "inc-1",
                "fingerprint": "fp-1",
                "event_type": "tracing_error",
                "severity": "warning",
                "title": "INJECT_TITLE_PAYLOAD",
                "summary": "INJECT_SUMMARY_PAYLOAD",
                "raw_event": {},
                "recent_events": [],
                "diagnostics_snapshot": {},
            }
        )
        start = prompt.index("<untrusted_event_telemetry>")
        end = prompt.index("</untrusted_event_telemetry>")
        self.assertGreater(prompt.index("INJECT_TITLE_PAYLOAD"), start)
        self.assertLess(prompt.index("INJECT_TITLE_PAYLOAD"), end)
        self.assertGreater(prompt.index("INJECT_SUMMARY_PAYLOAD"), start)
        self.assertLess(prompt.index("INJECT_SUMMARY_PAYLOAD"), end)

    def test_http_post_rejects_oversized_413_and_malformed_400(self):
        class FakeHandler(assistant_server.Handler):
            def __init__(self, method, path, headers, body_bytes):
                self.command = method
                self.path = path
                self.headers = headers
                self.rfile = io.BytesIO(body_bytes)
                self.wfile = io.BytesIO()
                self.responses = []
                self.request_version = "HTTP/1.1"
                self.close_connection = True

            def send_response(self, code, message=None):
                self.responses.append(code)

            def send_header(self, keyword, value):
                pass

            def end_headers(self):
                pass

            def address_string(self):
                return "127.0.0.1"

        auth_headers = {
            "Host": "127.0.0.1:8788",
            "Authorization": "Bearer test-assistant-secret",
        }
        with patch.dict(os.environ, {"ASSISTANT_AUTH_TOKEN": "test-assistant-secret"}):
            # Oversized -> 413
            h_big = FakeHandler(
                "POST",
                "/v1/config",
                {**auth_headers, "Content-Length": str(256 * 1024 + 1)},
                b"{}",
            )
            h_big.do_POST()
            self.assertEqual(h_big.responses[-1], 413)

            # Negative Content-Length -> 400
            h_neg = FakeHandler("POST", "/v1/config", {**auth_headers, "Content-Length": "-5"}, b"")
            h_neg.do_POST()
            self.assertEqual(h_neg.responses[-1], 400)

            # Malformed JSON -> 400
            bad_bytes = b"{not-json"
            h_bad = FakeHandler(
                "POST",
                "/v1/config",
                {**auth_headers, "Content-Length": str(len(bad_bytes))},
                bad_bytes,
            )
            h_bad.do_POST()
            self.assertEqual(h_bad.responses[-1], 400)
            resp_body = json.loads(h_bad.wfile.getvalue().decode("utf-8"))
            self.assertFalse(resp_body["ok"])

    def test_agy_429_resource_exhausted_retries_once_with_fallback_model(self):
        # 1) Diagnose model hits RESOURCE_EXHAUSTED (error_code: 429) -> retries once on distinct fallback
        calls_diag = []
        logged_events = []

        def diag_run(cmd, cwd=None, timeout=90):
            calls_diag.append(cmd)
            model_idx = cmd.index("--model") + 1
            used_model = cmd[model_idx]
            if len(calls_diag) == 1:
                self.assertEqual(used_model, "gemini-4-hydrogen-medium")
                return 1, "", '{"error":{"error_code":429,"status":"RESOURCE_EXHAUSTED"}}'
            self.assertEqual(used_model, "gemini-4-neon-medium")
            return 0, "diagnose-ok", ""

        def capture_log(level, event, **fields):
            logged_events.append({"level": level, "event": event, **fields})

        with patch.object(assistant_server, "_AGY_AUTH_COOLDOWN_UNTIL", 0.0), \
             patch.object(assistant_server, "find_agy_bin", return_value="/usr/local/bin/agy-guard"), \
             patch.object(assistant_server, "run_cmd", side_effect=diag_run), \
             patch.object(assistant_server, "log_event", side_effect=capture_log):
            ok, out, err, auth_req, backend, used_model = assistant_server.run_backend_prompt(
                "diagnose this error", mode="diagnose"
            )

        self.assertTrue(ok)
        self.assertEqual(out, "diagnose-ok")
        self.assertEqual(err, "")
        self.assertFalse(auth_req)
        self.assertEqual(backend, "agy")
        self.assertEqual(used_model, "gemini-4-neon-medium")
        self.assertEqual(len(calls_diag), 2)
        fb_events = [e for e in logged_events if e["event"] == "agy_model_429_fallback"]
        self.assertEqual(len(fb_events), 1)
        self.assertEqual(fb_events[0]["primary_model"], "gemini-4-hydrogen-medium")
        self.assertEqual(fb_events[0]["fallback_model"], "gemini-4-neon-medium")
        self.assertEqual(fb_events[0]["mode"], "diagnose")

        # 2) Repair model hits 429 twice -> uses configured DEFAULT_REPAIR_FALLBACK_MODEL once and stops
        calls_repair = []

        def repair_run(cmd, cwd=None, timeout=90):
            calls_repair.append(cmd)
            return 1, "", "RESOURCE_EXHAUSTED: error_code: 429"

        with patch.object(assistant_server, "_AGY_AUTH_COOLDOWN_UNTIL", 0.0), \
             patch.object(assistant_server, "DEFAULT_REPAIR_FALLBACK_MODEL", "gemini-3-flash"), \
             patch.object(assistant_server, "find_agy_bin", return_value="/usr/local/bin/agy-guard"), \
             patch.object(assistant_server, "run_cmd", side_effect=repair_run):
            ok_r, _, err_r, auth_r, _, model_r = assistant_server.run_backend_prompt(
                "fix bug", mode="repair"
            )

        self.assertFalse(ok_r)
        self.assertFalse(auth_r)
        self.assertIn("RESOURCE_EXHAUSTED", err_r)
        self.assertEqual(model_r, "gemini-3-flash")
        self.assertEqual(len(calls_repair), 2)
        self.assertEqual(calls_repair[0][calls_repair[0].index("--model") + 1], "gemini-4-neon-medium")
        self.assertEqual(calls_repair[1][calls_repair[1].index("--model") + 1], "gemini-3-flash")

    def _git(self, cwd, *args):
        proc = subprocess.run(
            ["git", *args],
            cwd=cwd,
            capture_output=True,
            text=True,
            check=True,
        )
        return proc.stdout.strip()

    def _create_incident(
        self,
        fingerprint,
        severity="warning",
        status="queued",
        event_type="tracing_error",
        **fields,
    ):
        _, payload = assistant_server.handle_auto_remediate(
            {
                "fingerprint": fingerprint,
                "severity": severity,
                "event_type": event_type,
                "title": f"Title for {fingerprint}",
                "async_mode": True,
            }
        )
        inc_id = payload["incident"]["id"]
        if status != "queued" or fields:
            assistant_server._update_incident(inc_id, status=status, **fields)
        return inc_id

    def test_clear_incident_tv_alerts_security_dedupe_and_best_effort(self):
        post_calls = []
        logged_events = []

        def fake_post(url, payload, timeout=4.0, **_kw):
            post_calls.append((url, payload, timeout))
            if "fail-alert" in url:
                return 500, {"error": "gateway error"}
            if "boom-alert" in url:
                raise RuntimeError("socket reset")
            return 200, {"ok": True}

        def capture_log(level, event, **fields):
            logged_events.append({"level": level, "event": event, **fields})

        invalid_ids = [
            "../foo",
            "a/b?x=1",
            ".",
            "..",
            "alert#frag",
            "bad space",
            "x" * 81,
            "ok\n/evil",
            123,
        ]
        with patch.object(assistant_server, "post_json", side_effect=fake_post), \
             patch.object(assistant_server, "log_event", side_effect=capture_log):
            for bad_id in invalid_ids:
                res = assistant_server._clear_incident_tv_alerts({"id": "inc-sec", "tv_alert_id": bad_id})
                self.assertEqual(res, [])
                self.assertEqual(post_calls, [], f"Invalid alert ID {bad_id!r} should never call post_json")

            rejected = [e for e in logged_events if e["event"] == "tv_alert_id_rejected"]
            self.assertEqual(len(rejected), len(invalid_ids))

            # Collects unique IDs across all 4 locations, skips invalid ones, logs non-200/errors best-effort
            mixed_inc = {
                "id": "inc-mix",
                "tv_alert_id": "repair-1",
                "repair": {
                    "tv_alert_id": "repair-1",
                    "tv_alert": {
                        "id": "fail-alert",
                        "alert": {"id": "boom-alert"},
                    },
                },
            }
            cleared = assistant_server._clear_incident_tv_alerts(mixed_inc)
            self.assertEqual(cleared, ["repair-1"])
            self.assertEqual(
                post_calls,
                [
                    (f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/repair-1/clear", {}, 5),
                    (f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/fail-alert/clear", {}, 5),
                    (f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/boom-alert/clear", {}, 5),
                ],
            )
            self.assertTrue(any(e["event"] == "tv_alert_clear_failed" for e in logged_events))
            self.assertTrue(any(e["event"] == "tv_alert_clear_error" for e in logged_events))

    def test_reconcile_skips_retried_incident_and_its_alerts(self):
        inc_id = self._create_incident(
            "reconcile:retry", status="verified_fail", pr_number=42, head_sha="old-head"
        )

        def fake_view(cmd, **kwargs):
            self.assertEqual(cmd[:4], ["gh", "pr", "view", "42"])
            assistant_server._update_incident(
                inc_id, status="queued", pr_number=None, head_sha=None, tv_alert_id="new-alert"
            )
            return 0, '{"state":"CLOSED","headRefOid":"old-head"}', ""

        with patch.object(assistant_server, "run_cmd", side_effect=fake_view), \
             patch.object(assistant_server, "_clear_incident_tv_alerts") as clear:
            self.assertEqual(assistant_server.reconcile_prs_once(), 0)
        current = assistant_server._get_incident_copy(inc_id)
        self.assertEqual(current["status"], "queued")
        self.assertIsNone(current["head_sha"])
        clear.assert_not_called()

    def test_reconcile_prs_syncs_when_running_sha_missing_and_clears_tv_alert(self):
        origin_dir = os.path.join(self.cfg_dir, "origin.git")
        seed_dir = os.path.join(self.cfg_dir, "seed")
        repo_dir = os.path.join(self.cfg_dir, "repo")
        os.makedirs(origin_dir, exist_ok=True)
        os.makedirs(seed_dir, exist_ok=True)
        self._git(origin_dir, "init", "--bare")
        self._git(origin_dir, "symbolic-ref", "HEAD", "refs/heads/main")

        self._git(seed_dir, "init")
        self._git(seed_dir, "checkout", "-B", "main")
        self._git(seed_dir, "config", "user.name", "Test")
        self._git(seed_dir, "config", "user.email", "test@monarr.local")
        with open(os.path.join(seed_dir, "file.txt"), "w", encoding="utf-8") as fh:
            fh.write("commit 1\n")
        self._git(seed_dir, "add", "file.txt")
        self._git(seed_dir, "commit", "-m", "merge commit")
        mc_sha = self._git(seed_dir, "rev-parse", "HEAD")
        self._git(seed_dir, "remote", "add", "origin", origin_dir)
        self._git(seed_dir, "push", "-u", "origin", "main")

        # Clone while origin main == mc_sha so REPO_DIR HEAD == mc_sha (ancestor check passes)
        self._git(self.cfg_dir, "clone", origin_dir, repo_dir)

        # Advance origin main to running_sha so REPO_DIR lacks running_sha git object
        with open(os.path.join(seed_dir, "file.txt"), "w", encoding="utf-8") as fh:
            fh.write("commit 2\n")
        self._git(seed_dir, "add", "file.txt")
        self._git(seed_dir, "commit", "-m", "later commit on main")
        running_sha = self._git(seed_dir, "rev-parse", "HEAD")
        self._git(seed_dir, "push", "origin", "main")

        inc_deployed = self._create_incident(
            "reconcile:stuck-pr-merged",
            status="pr_merged",
            pr_number=501,
            pr_url="https://github.com/getmonarr/monarr/pull/501",
            merge_commit_sha=mc_sha,
            tv_alert_id="repair-20261206-sync",
        )
        inc_closed = self._create_incident(
            "reconcile:closed-pr",
            status="pr_open",
            pr_number=502,
            pr_url="https://github.com/getmonarr/monarr/pull/502",
            tv_alert_id="incident-inc-502",
        )
        inc_still_merged = self._create_incident(
            "reconcile:not-yet-deployed",
            status="pr_merged",
            pr_number=503,
            pr_url="https://github.com/getmonarr/monarr/pull/503",
            merge_commit_sha=running_sha,
        )

        orig_run_cmd = assistant_server.run_cmd
        post_calls = []
        sync_spy = []
        orig_sync = assistant_server.sync_repo_locked

        def fake_run_cmd(cmd, cwd=None, timeout=60, extra_env=None):
            if cmd[:3] == ["gh", "pr", "view"]:
                pr_arg = cmd[3]
                if pr_arg == "501":
                    return (
                        0,
                        json.dumps(
                            {
                                "state": "MERGED",
                                "headRefOid": mc_sha,
                                "mergeCommit": {"oid": mc_sha},
                                "mergedAt": "2026-12-06T12:00:00Z",
                                "files": [],
                            }
                        ),
                        "",
                    )
                if pr_arg == "502":
                    return (
                        0,
                        json.dumps({"state": "CLOSED", "headRefOid": "sha-502", "files": []}),
                        "",
                    )
                if pr_arg == "503":
                    return (
                        0,
                        json.dumps(
                            {
                                "state": "MERGED",
                                "headRefOid": running_sha,
                                "mergeCommit": {"oid": "deadbeef" * 5},
                                "mergedAt": "2026-12-06T12:05:00Z",
                                "files": [],
                            }
                        ),
                        "",
                    )
            return orig_run_cmd(cmd, cwd=cwd, timeout=timeout, extra_env=extra_env)

        def spy_sync():
            res = orig_sync()
            sync_spy.append(res)
            return res

        def fake_post(url, payload, timeout=4.0, **_kw):
            self.assertFalse(assistant_server._INCIDENTS_LOCK.locked())
            post_calls.append((url, payload, timeout))
            return 200, {"ok": True}

        with patch.object(assistant_server, "REPO_DIR", repo_dir), \
             patch.object(assistant_server, "get_json", return_value=(200, {"git_sha": running_sha})), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_run_cmd), \
             patch.object(assistant_server, "sync_repo_locked", side_effect=spy_sync), \
             patch.object(assistant_server, "post_json", side_effect=fake_post):
            self.assertFalse(assistant_server._git_has_commit(running_sha))
            applied = assistant_server.reconcile_prs_once()
            self.assertTrue(assistant_server._git_has_commit(running_sha))

        self.assertEqual(applied, 3)
        self.assertEqual(len(sync_spy), 1)
        self.assertTrue(sync_spy[0][0])

        updated_dep = assistant_server._get_incident_copy(inc_deployed)
        self.assertEqual(updated_dep["status"], "deployed")
        self.assertTrue(updated_dep.get("deployed_at"))

        updated_closed = assistant_server._get_incident_copy(inc_closed)
        self.assertEqual(updated_closed["status"], "pr_closed")

        updated_merged = assistant_server._get_incident_copy(inc_still_merged)
        self.assertEqual(updated_merged["status"], "pr_merged")

        self.assertEqual(
            post_calls,
            [
                (f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/incident-inc-502/clear", {}, 5),
                (f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/repair-20261206-sync/clear", {}, 5),
            ],
        )

        # Also verify pr_open -> pr_merged clears its TV alert, while unchanged pr_merged does not re-clear
        inc_open_merged = self._create_incident(
            "reconcile:open-to-merged",
            status="pr_open",
            pr_number=504,
            pr_url="https://github.com/getmonarr/monarr/pull/504",
            tv_alert_id="repair-504",
        )
        assistant_server._update_incident(inc_still_merged, tv_alert_id="repair-503-keep")
        post_calls.clear()

        def fake_run_cmd_round2(cmd, cwd=None, timeout=60, extra_env=None):
            if cmd[:3] == ["gh", "pr", "view"]:
                pr_arg = cmd[3]
                if pr_arg == "503":
                    return (
                        0,
                        json.dumps(
                            {
                                "state": "MERGED",
                                "headRefOid": running_sha,
                                "mergeCommit": {"oid": "deadbeef" * 5},
                                "mergedAt": "2026-12-06T12:05:00Z",
                                "files": [],
                            }
                        ),
                        "",
                    )
                if pr_arg == "504":
                    return (
                        0,
                        json.dumps(
                            {
                                "state": "MERGED",
                                "headRefOid": running_sha,
                                "mergeCommit": {"oid": "cafebabe" * 5},
                                "mergedAt": "2026-12-06T12:06:00Z",
                                "files": [],
                            }
                        ),
                        "",
                    )
            return orig_run_cmd(cmd, cwd=cwd, timeout=timeout, extra_env=extra_env)

        with patch.object(assistant_server, "REPO_DIR", repo_dir), \
             patch.object(assistant_server, "get_json", return_value=(200, {"git_sha": running_sha})), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_run_cmd_round2), \
             patch.object(assistant_server, "sync_repo_locked", side_effect=spy_sync), \
             patch.object(assistant_server, "post_json", side_effect=fake_post):
            applied2 = assistant_server.reconcile_prs_once()

        self.assertEqual(applied2, 2)
        self.assertEqual(assistant_server._get_incident_copy(inc_open_merged)["status"], "pr_merged")
        self.assertEqual(assistant_server._get_incident_copy(inc_still_merged)["status"], "pr_merged")
        self.assertEqual(
            post_calls,
            [(f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/repair-504/clear", {}, 5)],
        )

    def test_tv_alert_id_persisted_and_cleared_across_lifecycle(self):
        assistant_server.handle_update_config({"auto_repair_enabled": True})
        # 1. Default tv_alerts_enabled=False skips TV gateway; opt-in tv_alerts_enabled=True posts and persists tv_alert_id
        wt_root = os.path.join(self.cfg_dir, "worktrees")
        repo_dir = os.path.join(self.cfg_dir, "repo-repair")
        os.makedirs(repo_dir, exist_ok=True)
        self._git(repo_dir, "init")
        self._git(repo_dir, "checkout", "-B", "main")
        self._git(repo_dir, "config", "user.name", "Test")
        self._git(repo_dir, "config", "user.email", "test@monarr.local")
        with open(os.path.join(repo_dir, "README.md"), "w", encoding="utf-8") as fh:
            fh.write("base\n")
        self._git(repo_dir, "add", "README.md")
        self._git(repo_dir, "commit", "-m", "init")
        self._git(repo_dir, "update-ref", "refs/remotes/origin/main", "HEAD")

        orig_run_cmd = assistant_server.run_cmd
        posted_alerts = []

        def fake_repair_prompt(prompt, mode="diagnose", cwd=None, timeout=90):
            if mode == "repair":
                with open(os.path.join(cwd, "README.md"), "a", encoding="utf-8") as fh:
                    fh.write("fixed\n")
                return True, "Updated README", "", False, "agy", "gemini-4-neon-medium"
            return (
                True,
                '{"root_cause":"bug","severity":"warning","remediation_kind":"code_fix","safe_to_auto_repair":true,"confidence":"high","proposed_fix":"edit readme","affected_files":["README.md"],"operator_steps":[]}',
                "",
                False,
                "agy",
                "gemini-4-hydrogen-medium",
            )

        def fake_repair_cmd(cmd, cwd=None, timeout=60, extra_env=None):
            if cmd[:3] == ["gh", "auth", "status"]:
                return 1, "", "not logged in"
            return orig_run_cmd(cmd, cwd=cwd, timeout=timeout, extra_env=extra_env)

        def capture_post(url, payload, timeout=4.0, **_kw):
            self.assertFalse(assistant_server._INCIDENTS_LOCK.locked())
            posted_alerts.append((url, payload, timeout))
            return 200, {"ok": True, "id": payload.get("id")}

        # Default off: handle_repair does not post to TV_GATEWAY_URL and tv_alert_id stays None
        inc_off = self._create_incident(
            "tv:repair-default-off",
            status="queued",
            event_type="repair_default_off", auto_repair=True,
        )
        with patch.object(assistant_server, "REPO_DIR", repo_dir), \
             patch.object(assistant_server, "WORKTREE_ROOT", wt_root), \
             patch.object(assistant_server, "sync_repo_locked", return_value=(True, "abc", "")), \
             patch.object(assistant_server, "run_backend_prompt", side_effect=fake_repair_prompt), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_repair_cmd), \
             patch.object(assistant_server, "post_json", side_effect=capture_post):
            assistant_server._process_incident(inc_off)
        off_copy = assistant_server._get_incident_copy(inc_off)
        self.assertEqual(off_copy["status"], "remediated")
        self.assertIsNone(off_copy.get("tv_alert_id"))
        self.assertFalse(off_copy["repair"]["tv_alert_sent"])
        self.assertIsNone(off_copy["repair"]["tv_alert_id"])
        self.assertEqual(off_copy["repair"]["alert_dispatch"]["tv_alerts_enabled"], False)
        self.assertEqual(posted_alerts, [])

        # Opt in: tv_alerts_enabled=True posts to TV gateway and persists tv_alert_id (even on same-second same-slug runs)
        assistant_server.handle_update_config({"tv_alerts_enabled": True})
        inc_rep = self._create_incident(
            "tv:repair-persist",
            status="queued",
            event_type="repair_default_off", auto_repair=True,
        )
        with patch.object(assistant_server, "REPO_DIR", repo_dir), \
             patch.object(assistant_server, "WORKTREE_ROOT", wt_root), \
             patch.object(assistant_server, "sync_repo_locked", return_value=(True, "abc", "")), \
             patch.object(assistant_server, "run_backend_prompt", side_effect=fake_repair_prompt), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_repair_cmd), \
             patch.object(assistant_server, "post_json", side_effect=capture_post):
            assistant_server._process_incident(inc_rep)

        rep_copy = assistant_server._get_incident_copy(inc_rep)
        self.assertEqual(rep_copy["status"], "remediated")
        self.assertTrue(rep_copy["repair"]["tv_alert_sent"])
        self.assertRegex(rep_copy["tv_alert_id"], r"^repair-\d{8}-\d{6}-")
        self.assertEqual(rep_copy["repair"]["tv_alert_id"], rep_copy["tv_alert_id"])
        self.assertEqual(posted_alerts[-1][0], f"{assistant_server.TV_GATEWAY_URL}/v1/alerts")
        self.assertEqual(posted_alerts[-1][1]["id"], rep_copy["tv_alert_id"])

        # 2. _process_incident persists tv_alert_id=f"incident-{inc_id}" on critical needs_repo_auth & diagnosed
        inc_crit_auth = self._create_incident("tv:crit-auth", auto_repair=True, severity="critical", status="queued")
        crit_fix_json = '{"root_cause":"auth broken","severity":"critical","remediation_kind":"code_fix","safe_to_auto_repair":true,"confidence":"high","proposed_fix":"fix","affected_files":["README.md"],"operator_steps":[]}'
        with patch.object(assistant_server, "sync_repo_locked", return_value=(False, "", "no gh")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, crit_fix_json, "", False, "agy", "m")), \
             patch.object(assistant_server, "post_json", side_effect=capture_post):
            assistant_server._process_incident(inc_crit_auth)
        self.assertEqual(
            assistant_server._get_incident_copy(inc_crit_auth)["tv_alert_id"],
            f"incident-{inc_crit_auth}",
        )

        inc_crit_diag = self._create_incident("tv:crit-diag", severity="critical", status="queued")
        crit_ops_json = '{"root_cause":"disk full","severity":"critical","remediation_kind":"operational_guidance","safe_to_auto_repair":false,"confidence":"high","proposed_fix":"","affected_files":[],"operator_steps":["Free space"]}'
        with patch.object(assistant_server, "sync_repo_locked", return_value=(True, "abc", "")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, crit_ops_json, "", False, "agy", "m")), \
             patch.object(assistant_server, "post_json", side_effect=capture_post):
            assistant_server._process_incident(inc_crit_diag)
        self.assertEqual(
            assistant_server._get_incident_copy(inc_crit_diag)["tv_alert_id"],
            f"incident-{inc_crit_diag}",
        )

        # 3. Clear on handle_incident_merge (pr_merged), NOT on blocked merge
        inc_merge = self._create_incident(
            "tv:merge-clear",
            status="verified_pass",
            pr_number=91,
            pr_url="https://github.com/getmonarr/monarr/pull/91",
            head_sha="sha-91",
            changed_files=["README.md"],
            blast_radius="low",
            verification={"status": "pass", "head_sha": "sha-91"},
            tv_alert_id="repair-91",
        )
        clear_urls = []

        def capture_clear(url, payload, timeout=4.0, **_kw):
            self.assertFalse(assistant_server._INCIDENTS_LOCK.locked())
            clear_urls.append(url)
            return 200, {"ok": True}

        def fake_gh_merge(cmd, cwd=None, timeout=45):
            if cmd[:3] == ["gh", "pr", "view"] and "state,headRefOid,mergeable" in cmd:
                return 0, '{"state":"OPEN","headRefOid":"sha-91","mergeable":"MERGEABLE"}', ""
            if cmd[:3] == ["gh", "pr", "merge"]:
                return 0, "Merged", ""
            if cmd[:3] == ["gh", "pr", "view"]:
                return 0, '{"mergeCommit":{"oid":"merge-91"},"mergedAt":"2026-12-06T12:10:00Z"}', ""
            return 0, "", ""

        with patch.object(assistant_server, "REPO_DIR", os.path.join(self.cfg_dir, "missing-repo")), \
             patch.object(assistant_server, "run_cmd", side_effect=fake_gh_merge), \
             patch.object(assistant_server, "post_json", side_effect=capture_clear):
            c_bad, _ = assistant_server.handle_incident_merge(inc_merge, {"head_sha": "wrong-sha"})
            self.assertEqual(c_bad, 412)
            self.assertEqual(clear_urls, [])

            c_ok, _ = assistant_server.handle_incident_merge(inc_merge, {"head_sha": "sha-91"})
            self.assertEqual(c_ok, 200)
        self.assertEqual(clear_urls, [f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/repair-91/clear"])

        # 4. Clear on handle_dismiss_incident (only on transition to dismissed=True)
        clear_urls.clear()
        with patch.object(assistant_server, "post_json", side_effect=capture_clear):
            c_dis, _ = assistant_server.handle_dismiss_incident({"incident_id": inc_crit_auth})
            self.assertEqual(c_dis, 200)
            # Re-dismissing already-dismissed incident does not re-clear
            c_dis2, _ = assistant_server.handle_dismiss_incident({"incident_id": inc_crit_auth})
            self.assertEqual(c_dis2, 200)
        self.assertEqual(
            clear_urls,
            [f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/incident-{inc_crit_auth}/clear"],
        )

        # 5. Clear on handle_resolve_incident
        clear_urls.clear()
        with patch.object(assistant_server, "post_json", side_effect=capture_clear):
            c_res, res_body = assistant_server.handle_resolve_incident({"incident_id": inc_crit_diag})
            self.assertEqual(c_res, 200)
            self.assertEqual(res_body["resolved_count"], 1)
        self.assertEqual(
            clear_urls,
            [f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/incident-{inc_crit_diag}/clear"],
        )

        # 6. Clear on handle_retry_incident (superseding prior alert)
        clear_urls.clear()
        inc_retry = self._create_incident(
            "tv:retry-clear",
            status="pr_open",
            pr_number=92,
            pr_url="https://github.com/getmonarr/monarr/pull/92",
            head_sha="sha-92",
            tv_alert_id="repair-92",
            repair={"tv_alert_id": "repair-92", "tv_alert": {"id": "repair-92-nested"}},
        )
        with patch.object(assistant_server, "run_cmd", return_value=(0, "Closed", "")), \
             patch.object(assistant_server, "post_json", side_effect=capture_clear):
            c_ret, ret_body = assistant_server.handle_retry_incident({"incident_id": inc_retry})
            self.assertEqual(c_ret, 202)
        self.assertEqual(
            clear_urls,
            [
                f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/repair-92/clear",
                f"{assistant_server.TV_GATEWAY_URL}/v1/alerts/repair-92-nested/clear",
            ],
        )
        self.assertIsNone(ret_body["incident"]["tv_alert_id"])
        self.assertIsNone(ret_body["incident"]["repair"])

    def test_tv_alerts_default_off_and_critical_preserves_existing_alert_id(self):
        with patch.object(assistant_server, "find_agy_bin", return_value=None), \
             patch.object(assistant_server, "find_bin", return_value=None), \
             patch.object(assistant_server, "probe_ollama", return_value=(False, [], False)):
            cfg_p = assistant_server.config_payload()
            hlth_p = assistant_server.health_payload()

        self.assertFalse(cfg_p["tv_alerts_enabled"])
        self.assertFalse(hlth_p["tv_alerts_enabled"])
        self.assertEqual(cfg_p["alert_route_mode"], "webhook")
        self.assertEqual(hlth_p["alert_route_mode"], "webhook")
        self.assertEqual(cfg_p["alert_webhook_url"], "")
        self.assertFalse(cfg_p["alert_webhook_token_configured"])
        self.assertFalse(hlth_p["alert_webhook_token_configured"])

        # Critical alert under default-off does not post to TV_GATEWAY_URL and does not overwrite prior tv_alert_id
        inc_id = self._create_incident(
            "tv:preserve-prior",
            severity="critical",
            status="queued",
            tv_alert_id="repair-historical-1",
        )
        crit_json = '{"root_cause":"disk full","severity":"critical","remediation_kind":"operational_guidance","safe_to_auto_repair":false,"confidence":"high","proposed_fix":"","affected_files":[],"operator_steps":[]}'
        with patch.object(assistant_server, "sync_repo_locked", return_value=(True, "abc", "")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, crit_json, "", False, "agy", "m")), \
             patch.object(assistant_server, "post_json") as mock_post:
            assistant_server._process_incident(inc_id)
        mock_post.assert_not_called()
        self.assertEqual(
            assistant_server._get_incident_copy(inc_id)["tv_alert_id"],
            "repair-historical-1",
        )

    def test_alert_rerouting_sinks_and_ntfy_crlf_sanitization(self):
        requests_seen = []

        class FakeResponse:
            def __init__(self, status=200, body=b'{"ok":true}'):
                self.status = status
                self._body = body

            def read(self):
                return self._body

            def __enter__(self):
                return self

            def __exit__(self, exc_type, exc, tb):
                return False

        def fake_urlopen(req, timeout=5.0):
            requests_seen.append(
                {
                    "url": req.full_url,
                    "headers": {k.lower(): v for k, v in req.header_items()},
                    "body": req.data,
                    "timeout": timeout,
                }
            )
            return FakeResponse(200, b'{"ok":true}')

        payload = {
            "id": "repair-1",
            "source": "monarr-assistant",
            "title": "Monarr Repair\r\nX-Injected: evil",
            "message": "Check PR #12",
            "action_url": "https://github.com/getmonarr/monarr/pull/12\nEvil: 1",
            "severity": "action_required",
        }

        def fake_getaddrinfo(host, port, *args, **kwargs):
            return [(2, 1, 6, "", ("93.184.216.34", port or 443))]

        with patch.object(assistant_server, "find_agy_bin", return_value=None), \
             patch.object(assistant_server, "find_bin", return_value=None), \
             patch.object(assistant_server, "probe_ollama", return_value=(False, [], False)), \
             patch.object(assistant_server.socket, "getaddrinfo", side_effect=fake_getaddrinfo), \
             patch.object(assistant_server._NO_REDIRECT_OPENER, "open", side_effect=fake_urlopen):
            # 1. webhook with Bearer token (public host)
            c1, _ = assistant_server.handle_update_config(
                {
                    "alert_route_mode": "webhook",
                    "alert_webhook_url": "https://hooks.example.org/hook",
                    "alert_webhook_token": "tok-webhook-123",
                }
            )
            self.assertEqual(c1, 200)
            d1 = assistant_server._dispatch_alert(payload)
            self.assertFalse(d1["tv_sent"])
            self.assertTrue(d1["routed"])
            self.assertEqual(d1["route_mode"], "webhook")
            self.assertEqual(d1["route_status"], 200)
            self.assertEqual(requests_seen[-1]["url"], "https://hooks.example.org/hook")
            self.assertEqual(requests_seen[-1]["headers"]["authorization"], "Bearer tok-webhook-123")
            self.assertEqual(json.loads(requests_seen[-1]["body"].decode("utf-8")), payload)

            # 2. homeassistant with env token fallback after clearing stored secret
            c2, _ = assistant_server.handle_update_config(
                {
                    "alert_route_mode": "homeassistant",
                    "alert_webhook_url": "https://ha.example.org:8123/api/services/notify/mobile",
                    "alert_webhook_token": "",
                }
            )
            self.assertEqual(c2, 200)
            with patch.dict(os.environ, {"ALERT_WEBHOOK_TOKEN": "ha-env-jwt"}):
                d2 = assistant_server._dispatch_alert(payload)
            self.assertTrue(d2["routed"])
            self.assertEqual(requests_seen[-1]["headers"]["authorization"], "Bearer ha-env-jwt")
            ha_body = json.loads(requests_seen[-1]["body"].decode("utf-8"))
            self.assertEqual(ha_body["title"], payload["title"])
            self.assertEqual(ha_body["message"], payload["message"])
            self.assertEqual(
                ha_body["data"],
                {
                    "url": payload["action_url"],
                    "clickAction": payload["action_url"],
                    "tag": "repair-1",
                },
            )

            # 3. discord (no auth header)
            c3, _ = assistant_server.handle_update_config(
                {
                    "alert_route_mode": "discord",
                    "alert_webhook_url": "https://discord.com/api/webhooks/1/abc",
                }
            )
            self.assertEqual(c3, 200)
            d3 = assistant_server._dispatch_alert(payload)
            self.assertTrue(d3["routed"])
            self.assertNotIn("authorization", requests_seen[-1]["headers"])
            disc_body = json.loads(requests_seen[-1]["body"].decode("utf-8"))
            self.assertEqual(
                disc_body["content"],
                f"**{payload['title']}**\n{payload['message']}\n{payload['action_url']}",
            )

            # 4. ntfy (UTF-8 text body + CRLF-stripped Title/Click/Tags/Authorization)
            c4, _ = assistant_server.handle_update_config(
                {
                    "alert_route_mode": "ntfy",
                    "alert_webhook_url": "https://ntfy.sh/monarr-alerts",
                    "alert_webhook_token": "ntfy-secret-99",
                }
            )
            self.assertEqual(c4, 200)
            d4 = assistant_server._dispatch_alert(payload)
            self.assertTrue(d4["routed"])
            ntfy_req = requests_seen[-1]
            self.assertEqual(ntfy_req["body"], b"Check PR #12")
            self.assertEqual(ntfy_req["headers"]["content-type"], "text/plain; charset=utf-8")
            self.assertEqual(ntfy_req["headers"]["tags"], "warning")
            self.assertEqual(ntfy_req["headers"]["authorization"], "Bearer ntfy-secret-99")
            self.assertNotIn("\r", ntfy_req["headers"]["title"])
            self.assertNotIn("\n", ntfy_req["headers"]["title"])
            self.assertNotIn("\r", ntfy_req["headers"]["click"])
            self.assertNotIn("\n", ntfy_req["headers"]["click"])

            # 5. none mode suppresses webhook routing
            count_before = len(requests_seen)
            c5, _ = assistant_server.handle_update_config({"alert_route_mode": "none"})
            self.assertEqual(c5, 200)
            d5 = assistant_server._dispatch_alert(payload)
            self.assertFalse(d5["routed"])
            self.assertEqual(len(requests_seen), count_before)

    def test_alert_config_validation_and_token_redaction(self):
        def fake_getaddrinfo(host, port, *args, **kwargs):
            return [(2, 1, 6, "", ("93.184.216.34", port or 443))]

        with patch.object(assistant_server, "find_agy_bin", return_value=None), \
             patch.object(assistant_server, "find_bin", return_value=None), \
             patch.object(assistant_server, "probe_ollama", return_value=(False, [], False)), \
             patch.object(assistant_server.socket, "getaddrinfo", side_effect=fake_getaddrinfo):
            # Invalid route mode -> 400
            c_mode, _ = assistant_server.handle_update_config({"alert_route_mode": "slack"})
            self.assertEqual(c_mode, 400)

            # Invalid / SSRF metadata / private / loopback / port-0 / CRLF URLs -> 400
            bad_urls = [
                "ftp://example.com/hook",
                "file:///etc/passwd",
                "javascript:alert(1)",
                "http://169.254.169.254/latest/meta-data/",
                "http://169.254.12.34/link-local",
                "http://100.100.100.200/latest/meta-data/",
                "http://[fd00:ec2::254]/latest/meta-data/",
                "http://[::ffff:169.254.169.254]/latest",
                "http://127.0.0.1:8123/api/services/notify/app",
                "http://[::1]:8123/hook",
                "http://localhost:8123/hook",
                "http://10.0.0.5/hook",
                "http://172.16.0.5/hook",
                "https://192.168.1.44:8443/hook",
                "https://example.com:0/hook",
                "https://metadata.google.internal/computeMetadata/v1/",
                "https://example.com/hook\r\nX-Injected: 1",
                "https://example.com/hook\n",
                "https://example.com/has space",
                "https://example.com/" + ("a" * 490),
            ]
            for bad_url in bad_urls:
                c_url, _ = assistant_server.handle_update_config({"alert_webhook_url": bad_url})
                self.assertEqual(c_url, 400, f"Expected 400 for invalid URL {bad_url!r}")
                self.assertFalse(assistant_server._validate_alert_webhook_url(bad_url))

            # CRLF in token -> 400
            c_tok, _ = assistant_server.handle_update_config({"alert_webhook_token": "abc\r\ndef"})
            self.assertEqual(c_tok, 400)

            # Public URL allowed, userinfo/query redacted, token write-only
            secret_tok = "super-write-only-webhook-token-999"
            c_ok, cfg_resp = assistant_server.handle_update_config(
                {
                    "alert_route_mode": "webhook",
                    "alert_webhook_url": "https://user:pass@93.184.216.34:8443/hook?token=urlleak#frag",
                    "alert_webhook_token": secret_tok,
                }
            )
            self.assertEqual(c_ok, 200)
            hlth_resp = assistant_server.health_payload()
            for snap in (cfg_resp, hlth_resp):
                self.assertEqual(snap["alert_webhook_url"], "https://93.184.216.34:8443/hook")
                self.assertTrue(snap["alert_webhook_token_configured"])
                self.assertNotIn("alert_webhook_token", snap)
                serialized = json.dumps(snap)
                self.assertNotIn(secret_tok, serialized)
                self.assertNotIn("pass", serialized)
                self.assertNotIn("urlleak", serialized)

            # Clearing URL and token via empty string
            c_clr, clr_resp = assistant_server.handle_update_config(
                {"alert_webhook_url": "", "alert_webhook_token": ""}
            )
            self.assertEqual(c_clr, 200)
            self.assertEqual(clr_resp["alert_webhook_url"], "")
            self.assertFalse(clr_resp["alert_webhook_token_configured"])

    def test_http_auth_fail_closed_and_host_header_guard(self):
        class FakeHandler(assistant_server.Handler):
            def __init__(self, method, path, headers, body_bytes=b""):
                self.command = method
                self.path = path
                self.headers = headers
                self.rfile = io.BytesIO(body_bytes)
                self.wfile = io.BytesIO()
                self.responses = []
                self.sent_headers = {}
                self.request_version = "HTTP/1.1"
                self.close_connection = True

            def send_response(self, code, message=None):
                self.responses.append(code)

            def send_header(self, keyword, value):
                self.sent_headers[keyword.lower()] = value

            def end_headers(self):
                pass

            def address_string(self):
                return "127.0.0.1"

        body = b'{"backend":"agy"}'
        # 1. Unset ASSISTANT_AUTH_TOKEN fails closed with 401 on POST /v1/config and GET /health
        with patch.dict(os.environ, {"ASSISTANT_AUTH_TOKEN": ""}):
            h_unset = FakeHandler(
                "POST",
                "/v1/config",
                {"Host": "127.0.0.1:8788", "Content-Length": str(len(body))},
                body,
            )
            h_unset.do_POST()
            self.assertEqual(h_unset.responses[-1], 401)
            self.assertEqual(h_unset.sent_headers.get("www-authenticate"), "Bearer")

            h_health = FakeHandler("GET", "/health", {"Host": "localhost:8788"})
            h_health.do_GET()
            self.assertEqual(h_health.responses[-1], 401)

            # Minimal /healthz stays unauthenticated with zero state leakage
            h_z = FakeHandler("GET", "/healthz", {"Host": "127.0.0.1:8788"})
            h_z.do_GET()
            self.assertEqual(h_z.responses[-1], 200)
            self.assertEqual(json.loads(h_z.wfile.getvalue().decode("utf-8")), {"status": "ok"})

        # 2. Wrong / missing Bearer token -> 401; evil Host -> 403; valid Bearer -> 200
        with patch.dict(os.environ, {"ASSISTANT_AUTH_TOKEN": "s3cr3t-tok"}):
            h_missing = FakeHandler("POST", "/v1/config", {"Host": "127.0.0.1:8788"}, body)
            h_missing.do_POST()
            self.assertEqual(h_missing.responses[-1], 401)

            h_wrong = FakeHandler(
                "POST",
                "/v1/config",
                {"Host": "[::1]:8788", "Authorization": "Bearer wrong-tok"},
                body,
            )
            h_wrong.do_POST()
            self.assertEqual(h_wrong.responses[-1], 401)

            h_rebind = FakeHandler(
                "POST",
                "/v1/config",
                {"Host": "attacker.example.com:8788", "Authorization": "Bearer s3cr3t-tok"},
                body,
            )
            h_rebind.do_POST()
            self.assertEqual(h_rebind.responses[-1], 403)

            with patch.object(assistant_server, "find_agy_bin", return_value=None), \
                 patch.object(assistant_server, "find_bin", return_value=None), \
                 patch.object(assistant_server, "probe_ollama", return_value=(False, [], False)):
                h_ok = FakeHandler(
                    "POST",
                    "/v1/config",
                    {
                        "Host": "127.0.0.1:8788",
                        "Authorization": "Bearer s3cr3t-tok",
                        "Content-Length": str(len(body)),
                    },
                    body,
                )
                h_ok.do_POST()
                self.assertEqual(h_ok.responses[-1], 200)

    def test_ollama_url_ssrf_blocks_metadata_and_allows_lan(self):
        bad_ollama_urls = [
            "http://169.254.169.254",
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.42.1:11434",
            "http://100.100.100.200/latest/meta-data/",
            "http://[fd00:ec2::254]:11434",
            "http://[::ffff:169.254.169.254]:11434",
            "http://metadata.google.internal",
            "http://127.0.0.1:0",
            "ftp://127.0.0.1:11434",
            "file:///etc/passwd",
        ]
        with patch.object(assistant_server, "find_agy_bin", return_value=None), \
             patch.object(assistant_server, "find_bin", return_value=None), \
             patch.object(assistant_server, "probe_ollama", return_value=(False, [], False)):
            for url in bad_ollama_urls:
                code, _ = assistant_server.handle_update_config({"ollama_url": url})
                self.assertEqual(code, 400, f"Expected 400 for ollama_url={url!r}")
                p_code, _ = assistant_server.handle_ollama_pull({"model": "llama3.2", "ollama_url": url})
                self.assertEqual(p_code, 400, f"Expected 400 on pull for ollama_url={url!r}")
                i_code, _ = assistant_server.handle_install_backend({"backend": "ollama", "ollama_url": url})
                self.assertEqual(i_code, 400, f"Expected 400 on install for ollama_url={url!r}")

            # DNS resolving to metadata IP is also rejected
            with patch.object(
                assistant_server.socket,
                "getaddrinfo",
                return_value=[(2, 1, 6, "", ("169.254.169.254", 11434))],
            ):
                code_dns, _ = assistant_server.handle_update_config(
                    {"ollama_url": "http://rebind.example.org:11434"}
                )
                self.assertEqual(code_dns, 400)

            # Loopback & LAN RFC1918 remain valid for Ollama
            for ok_url in ("http://127.0.0.1:11434", "http://192.168.1.50:11434"):
                code_ok, _ = assistant_server.handle_update_config({"ollama_url": ok_url})
                self.assertEqual(code_ok, 200, f"Expected 200 for ollama_url={ok_url!r}")

    def test_webhook_dns_rebinding_and_http_redirects_blocked(self):
        # 1. Domain resolving to private/loopback/metadata IP is rejected
        for private_ip in ("127.0.0.1", "10.0.0.1", "192.168.1.10", "169.254.169.254", "100.100.100.200"):
            with patch.object(
                assistant_server.socket,
                "getaddrinfo",
                return_value=[(2, 1, 6, "", (private_ip, 443))],
            ):
                code, _ = assistant_server.handle_update_config(
                    {"alert_webhook_url": "https://rebind.example.org/hook"}
                )
                self.assertEqual(code, 400, f"Expected 400 when DNS returns {private_ip}")
                st, resp = assistant_server._post_alert_request(
                    "https://rebind.example.org/hook", b"{}", "application/json"
                )
                self.assertEqual(st, 0)
                self.assertFalse(resp["ok"])

        # 2. _NoRedirectHandler rejects 302 redirect outright (never follows to internal target)
        handler = assistant_server._NoRedirectHandler()
        req = assistant_server.urllib.request.Request("https://hooks.example.org/hook")
        with self.assertRaises(assistant_server.urllib.error.HTTPError) as ctx:
            handler.redirect_request(
                req,
                io.BytesIO(b""),
                302,
                "Found",
                {"Location": "http://169.254.169.254/latest/meta-data/"},
                "http://169.254.169.254/latest/meta-data/",
            )
        self.assertEqual(ctx.exception.code, 302)
        self.assertIn("SSRF", str(ctx.exception.reason))

    def test_auto_merge_cannot_bypass_high_blast_confirm_phrase(self):
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "runtime:high-blast-no-bypass",
                "severity": "error",
                "event_type": "tracing_error",
                "title": "High-blast client change",
                "async_mode": True,
            }
        )
        inc_id = p1["incident"]["id"]
        assistant_server._update_incident(
            inc_id,
            status="pr_open",
            pr_number=91,
            pr_url="https://github.com/getmonarr/monarr/pull/91",
            head_sha="sha-high-91",
            changed_files=["crates/monarr-clients/src/qbit_sync.rs"],
            blast_radius="low",  # even if stale cached blast_radius is lower
        )
        _, preview = assistant_server.handle_list_incidents()
        self.assertEqual(preview["incidents"][0]["blast_radius"], "high")
        self.assertEqual(assistant_server._get_incident_copy(inc_id)["blast_radius"], "low")
        cfg = assistant_server.load_config()
        cfg["auto_merge_enabled"] = True
        assistant_server.save_config(cfg)

        # Verification auto-merge MUST NOT merge high-blast PR without confirm_phrase
        with patch.object(assistant_server, "run_cmd") as mock_cmd:
            c_ver, body = assistant_server.handle_incident_verification(
                inc_id,
                {
                    "head_sha": "sha-high-91",
                    "status": "pass",
                    "auto_merge": True,
                    "runner": "mac-verifier",
                    "summary": "Passed",
                },
            )
            self.assertEqual(c_ver, 200)
            self.assertEqual(body["incident"]["status"], "verified_pass")
            self.assertEqual(body["auto_merge"]["status_code"], 400)
            self.assertIn("confirm_phrase='merge #91'", body["auto_merge"]["error"])

            # Direct merge call with auto_merge=True also blocked without confirm_phrase
            c_m, m_body = assistant_server.handle_incident_merge(
                inc_id,
                {"head_sha": "sha-high-91", "auto_merge": True},
            )
            self.assertEqual(c_m, 400)
            self.assertIn("confirm_phrase='merge #91'", m_body["error"])
            mock_cmd.assert_not_called()


if __name__ == "__main__":
    unittest.main()
