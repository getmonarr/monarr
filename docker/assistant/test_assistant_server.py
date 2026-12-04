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
        self.assertEqual(inc1["status"], "pr_open")
        self.assertEqual(inc1["pr_number"], 99)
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

    def test_detect_agy_oauth_token_and_auth_cooldown_on_78(self):
        fake_home = os.path.join(self.cfg_dir, "home")
        tok_dir = os.path.join(fake_home, ".gemini", "antigravity-cli")
        os.makedirs(tok_dir, exist_ok=True)
        with open(os.path.join(tok_dir, "antigravity-oauth-token"), "w", encoding="utf-8") as fh:
            fh.write('{"token":{"access_token":"x","refresh_token":"y","expiry":"2030-01-01T00:00:00Z"},"id_token_email":"a@b.com"}')

        with patch.object(assistant_server, "HOME_DIR", fake_home):
            self.assertTrue(assistant_server.detect_agy_credentials_present({}))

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
        self.assertEqual(assistant_server.classify_blast_radius(["crates/monarr-bt/src/swarm.rs"]), "high")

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
            changed_files=["crates/monarr-bt/src/swarm.rs"],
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
                "summary": "cargo test -p monarr-bt passed",
                "tests_run": ["cargo test -p monarr-bt"],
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
            changed_files=["crates/monarr-bt/src/swarm.rs"],
            blast_radius="high",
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
                    "tests_run": ["cargo test -p monarr-bt"],
                },
            )
        self.assertEqual(c_ver, 200)
        self.assertEqual(body["incident"]["status"], "pr_merged")
        self.assertTrue(body["auto_merge"]["merged"])
        self.assertTrue(body["auto_merge"]["repo_synced"])
        self.assertEqual(body["auto_merge"]["repo_head"], "merge-auto-8")
        self.assertEqual(len(sync_calls), 1)


if __name__ == "__main__":
    unittest.main()
