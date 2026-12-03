#!/usr/bin/env python3
"""Unit tests for Monarr Assistant autonomous research & remediation pipeline."""

import os
import queue
import sys
import tempfile
import threading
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
        ]
        for p in self.patches:
            p.start()
            self.addCleanup(p.stop)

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
        # 1. code_fix + safe_to_auto_repair + ok_sync=True -> remediated
        _, p1 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "guardian:btn_account_alert:btn",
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
        self.assertEqual(inc1["status"], "remediated")
        self.assertEqual(inc1["repair"]["pr_url"], "https://github.com/getmonarr/monarr/pull/99")

        # 2. code_fix + safe_to_auto_repair + ok_sync=False -> needs_repo_auth
        _, p2 = assistant_server.handle_auto_remediate(
            {
                "fingerprint": "module_failed:racer",
                "severity": "critical",
                "event_type": "module_state_changed",
                "title": "racer failed",
                "async_mode": True,
            }
        )
        id2 = p2["incident"]["id"]
        with patch.object(assistant_server, "sync_repo_locked", return_value=(False, "", "no gh creds")), \
             patch.object(assistant_server, "run_backend_prompt", return_value=(True, verdict_json, "", False, "agy", "gemini-4-hydrogen-medium")), \
             patch.object(assistant_server, "post_json", return_value=(200, {"ok": True})) as mock_tv:
            assistant_server._process_incident(id2)
        inc2 = assistant_server._get_incident_copy(id2)
        self.assertEqual(inc2["status"], "needs_repo_auth")
        self.assertIn("gh auth login", inc2["sync_warning"])
        mock_tv.assert_called_once()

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

    def test_sync_compat_mode_waits_and_returns_flat_schema(self):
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
                    "fingerprint": "ui-null-1",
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

    def test_agy_repair_mode_enables_headless_permissions(self):
        cmds = []

        def fake_run(cmd, cwd=None, timeout=90):
            cmds.append(cmd)
            return 0, "ok", ""

        with patch.object(assistant_server, "find_bin", return_value="/usr/local/bin/agy"), \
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


if __name__ == "__main__":
    unittest.main()
