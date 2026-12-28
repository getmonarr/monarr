"""Offline checks for release planning and both sides of a rollback."""
import json
import tempfile
import unittest
from pathlib import Path

from . import module_gate as gate


class ReleaseGateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "plan.json"
        self.previous = {"profile": gate.PREVIOUS, "git_sha": "a" * 12}
        self.candidate = {"profile": gate.SWARM_OFF, "git_sha": "b" * 12}
        self.plan = {"previous": self.previous, "candidate": self.candidate}
        self.path.write_text(json.dumps(self.plan), encoding="utf-8")
        self.digest = "d" * 64

    def manifest(self):
        return {
            "git_sha": self.candidate["git_sha"],
            "binary_sha256": self.digest,
            "features": "full",
            "expected_compiled_module_ids": sorted(gate.FULL),
            "expected_compiled_modules": 27,
            "served_assets_sha256": {route: self.digest for route in gate.ASSET_ROUTES},
        }

    def live(self, spec):
        ids = gate.PROFILES[spec["profile"]]
        status = {"git_sha": spec["git_sha"], "compiled_modules": len(ids), "running_modules": 26}
        rows = [{"id": name, "compiled": True, "enabled": name != "swarm",
                 "state": "disabled" if name == "swarm" else "running", "healthy": name != "swarm"}
                for name in sorted(ids)]
        return status, {"modules": rows}

    def test_distinct_versions_on_upgrade_and_rollback(self):
        plan = gate.release_plan(self.path)
        self.assertEqual(plan, self.plan)
        for role in ("previous", "candidate", "previous"):
            spec = plan[role]
            status, live = self.live(spec)
            gate.check_modules(status, live, spec)
            status["git_sha"] = "c" * 12
            with self.assertRaisesRegex(RuntimeError, "reviewed version"):
                gate.check_modules(status, live, spec)

    def test_equal_counts_cannot_hide_wrong_module_or_wrong_service_state(self):
        for change in ("extra", "missing", "duplicate", "renamed", "swapped", "not_compiled",
                       "no_health", "unhealthy", "degraded", "last_error"):
            with self.subTest(change=change):
                status, live = self.live(self.candidate)
                rows = live["modules"]
                swarm = next(r for r in rows if r["id"] == "swarm")
                if change == "extra":
                    rows.append(dict(rows[0], id="extra"))
                if change == "missing":
                    rows.remove(swarm)
                if change == "duplicate":
                    rows[0]["id"] = rows[1]["id"]
                if change == "renamed":
                    rows[0]["id"] = "removed"
                if change == "swapped":
                    rows[0].update(enabled=False, state="disabled", healthy=False)
                    swarm.update(enabled=True, state="running", healthy=True)
                if change == "not_compiled":
                    swarm["compiled"] = False
                if change == "no_health":
                    rows[0].pop("healthy")
                if change == "unhealthy":
                    rows[0]["healthy"] = False
                if change == "degraded":
                    rows[0]["state"] = "degraded"
                if change == "last_error":
                    rows[0]["last_error"] = "private failure detail"
                with self.assertRaises(RuntimeError) as err:
                    gate.check_modules(status, live, self.candidate)
                self.assertNotIn("private failure detail", str(err.exception))

    def test_no_automatic_transition_or_unreviewed_service_exceptions(self):
        manifest = self.manifest()
        with self.assertRaises(RuntimeError):
            gate.check_bundle(manifest, gate.release_plan()["candidate"], manifest["git_sha"], self.digest)
        with self.assertRaises(RuntimeError):
            gate.release_plan(legacy_count=27)
        with self.assertRaises(RuntimeError):
            gate.release_plan(self.path, legacy_count=25)
        for candidate in [self.previous, dict(self.candidate, git_sha="HEAD"),
                          dict(self.candidate, profile="anything"), dict(self.candidate, ignore=["plex"])]:
            self.path.write_text(json.dumps(dict(self.plan, candidate=candidate)), encoding="utf-8")
            with self.assertRaises(RuntimeError):
                gate.release_plan(self.path)
        self.path.write_text('{"previous":{}, "previous":{}, "candidate":{}}', encoding="utf-8")
        with self.assertRaisesRegex(RuntimeError, "Duplicate"):
            gate.release_plan(self.path)

    def test_bundle_pins_exact_candidate_and_every_served_asset(self):
        def check(m):
            gate.check_bundle(m, self.candidate, self.candidate["git_sha"], self.digest)

        self.assertEqual(len(gate.ASSET_ROUTES), 19)
        check(self.manifest())
        for field in self.manifest():
            with self.subTest(field=field):
                m = self.manifest()
                del m[field]
                with self.assertRaises(RuntimeError):
                    check(m)
        m = self.manifest()
        m["served_assets_sha256"].pop("/assets/monarr-swarm.wasm")
        with self.assertRaises(RuntimeError):
            check(m)
        m = self.manifest()
        m["expected_compiled_module_ids"][0] = "new-service"
        with self.assertRaises(RuntimeError):
            check(m)
        m = self.manifest()
        m["binary_sha256"] = "e" * 64
        with self.assertRaises(RuntimeError):
            check(m)
        gate.check_bundle(dict(m, expected_compiled_modules=26, expected_compiled_module_ids=sorted(gate.BASELINE)),
                          gate.release_plan()["candidate"], m["git_sha"], m["binary_sha256"])
