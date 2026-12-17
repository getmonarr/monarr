#!/usr/bin/env python3
"""Standalone P00-C dual-evaluator parity check for arr_coverage.py and xtask coverage.

Uses an already-built xtask binary (--xtask PATH) and temporary external synthetic
overlays only. Never writes inside the checkout or reads installation state.
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PY_EVALUATOR = ROOT / "scripts" / "arr_coverage.py"

HASH_A = "a" * 64
HASH_B = "b" * 64
HASH_C = "c" * 64
HASH_D = "d" * 64


def run_json(cmd):
    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(
            f"command failed ({proc.returncode}): {' '.join(cmd)}\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )
    return json.loads(proc.stdout)


def evaluate_both(xtask_path, overlay_path=None):
    py_cmd = [sys.executable, str(PY_EVALUATOR), "--json"]
    rs_cmd = [str(xtask_path), "coverage", "--json"]
    if overlay_path is not None:
        resolved = overlay_path.resolve()
        if resolved.is_relative_to(ROOT):
            raise AssertionError(f"synthetic overlay must be outside checkout: {resolved}")
        py_cmd.extend(["--overlay", str(resolved)])
        rs_cmd.extend(["--overlay", str(resolved)])
    return run_json(py_cmd), run_json(rs_cmd)


def normalize_observation(obs):
    return {
        "key": obs["key"],
        "instance": obs["instance"],
        "consumer": obs["consumer"],
        "inventory": obs["inventory"],
        "evidence": obs["evidence"],
        "outcome": obs["outcome"],
        "revision": obs["revision"],
        "disposition": obs["disposition"],
        "observation_sha256": obs.get("observation_sha256"),
    }


def assert_observation_parity(py_out, rs_out):
    py_obs = [normalize_observation(row) for row in py_out["observations"]]
    rs_obs = [normalize_observation(row) for row in rs_out["observations"]]
    if py_obs != rs_obs:
        raise AssertionError(
            "observation parity mismatch between arr_coverage.py and xtask:\n"
            f"python={json.dumps(py_obs, indent=2)}\n"
            f"rust={json.dumps(rs_obs, indent=2)}"
        )
    return py_obs


def make_obs(fingerprints, key, instance="syn-inst-1", consumer="syn-cons-1", **overrides):
    row = {
        "instance": instance,
        "consumer": consumer,
        "key": key,
        "inventory": "complete",
        "version": "synthetic-v1",
        "tested_version": "synthetic-v1",
        "inputs_digest": "synthetic-digest-1",
        "tested_inputs_digest": "synthetic-digest-1",
        "fingerprint": fingerprints[key],
        "verified_revision": "synthetic-rev-1",
        "evidence": "fixture",
        "outcome": "passed",
    }
    row.update(overrides)
    return row


def write_overlay(tmpdir, name, rows):
    path = Path(tmpdir) / name
    path.write_text(json.dumps(rows, indent=2), encoding="utf-8")
    return path


def test_baseline_inventory_parity(xtask_path):
    py_out, rs_out = evaluate_both(xtask_path)
    summary_keys = (
        "discovered",
        "workflows",
        "workflows_with_tests",
        "api",
        "baseline_path_candidates",
        "path_candidates",
        "unmatched",
        "case_sensitive",
        "routers",
    )
    for field in summary_keys:
        if py_out[field] != rs_out[field]:
            raise AssertionError(f"baseline {field} mismatch: py={py_out[field]} rs={rs_out[field]}")
    py_caps = {cap["key"]: cap for cap in py_out["capabilities"]}
    rs_caps = {cap["key"]: cap for cap in rs_out["capabilities"]}
    if py_caps != rs_caps:
        raise AssertionError("baseline capability inventory/fingerprint mismatch")
    return {key: cap["fingerprint"] for key, cap in py_caps.items()}


def test_positive_evidence_and_dependency_chain_parity(xtask_path, fingerprints, tmpdir):
    parent = make_obs(fingerprints, "sonarr.monitor", consumer="syn-parent")
    parent_res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "01_parent.json", [parent]))
    )
    if parent_res[0]["outcome"] != "passed" or not parent_res[0]["observation_sha256"]:
        raise AssertionError(f"expected usable positive parent evidence: {parent_res[0]}")
    parent_sha = parent_res[0]["observation_sha256"]

    child = make_obs(
        fingerprints,
        "seerr.fulfillment",
        consumer="syn-child",
        depends_on=[parent_sha],
    )
    child_res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "02_child.json", [child, parent]))
    )
    if child_res[0]["outcome"] != "passed" or not child_res[0]["observation_sha256"]:
        raise AssertionError(f"expected usable positive child evidence: {child_res[0]}")
    child_sha = child_res[0]["observation_sha256"]

    grandchild = make_obs(
        fingerprints,
        "radarr.upgrade",
        consumer="syn-grandchild",
        depends_on=[child_sha],
    )
    unrelated = make_obs(fingerprints, "prowlarr.sync", consumer="syn-unrelated")
    backup_ok = make_obs(
        fingerprints,
        "sonarr.v3.command.backup",
        consumer="syn-backup-ok",
        backup={
            "before_sha256": None,
            "after_sha256": HASH_A,
            "source_sha256": HASH_B,
            "restored_sha256": HASH_B,
        },
    )
    chain_rows = [grandchild, child, parent, unrelated, backup_ok]
    chain_res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "03_positive_chain.json", chain_rows))
    )
    for row in chain_res:
        if row["outcome"] != "passed" or row["evidence"] != "fixture" or not row["observation_sha256"]:
            raise AssertionError(f"expected passing positive chain row: {row}")
    return {
        "parent": parent,
        "child": child,
        "grandchild": grandchild,
        "unrelated": unrelated,
        "chain_hashes": [row["observation_sha256"] for row in chain_res],
    }


def test_stale_digest_transitive_rejection_parity(xtask_path, tmpdir, chain):
    # 1. Stale inputs_digest on parent invalidates parent, child, and grandchild transitively.
    stale_parent = dict(chain["parent"], inputs_digest="synthetic-digest-2")
    stale_rows = [chain["grandchild"], chain["child"], stale_parent, chain["unrelated"]]
    stale_res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "04_stale_digest.json", stale_rows))
    )
    for idx in (0, 1, 2):
        row = stale_res[idx]
        if row["outcome"] != "unknown" or row["evidence"] != "unknown" or row["revision"] is not None:
            raise AssertionError(f"expected transitive rejection for row {idx}: {row}")
        if row["observation_sha256"] is not None:
            raise AssertionError(f"rejected row must not emit observation_sha256: {row}")
    if stale_res[3]["outcome"] != "passed" or stale_res[3]["observation_sha256"] != chain["chain_hashes"][3]:
        raise AssertionError(f"unrelated observation should remain intact: {stale_res[3]}")

    # 2. Re-verifying parent under a new version passes parent, but still rejects stale dependents.
    bumped_parent = dict(
        chain["parent"],
        version="synthetic-v2",
        tested_version="synthetic-v2",
    )
    bumped_rows = [chain["grandchild"], chain["child"], bumped_parent, chain["unrelated"]]
    bumped_res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "05_bumped_parent.json", bumped_rows))
    )
    for idx in (0, 1):
        row = bumped_res[idx]
        if row["outcome"] != "unknown" or row["evidence"] != "unknown" or row["revision"] is not None:
            raise AssertionError(f"expected stale-pin dependent rejection for row {idx}: {row}")
        if row["observation_sha256"] is not None:
            raise AssertionError(f"stale dependent must not emit observation_sha256: {row}")
    if bumped_res[2]["outcome"] != "passed" or bumped_res[2]["observation_sha256"] == chain["chain_hashes"][2]:
        raise AssertionError(f"bumped parent should pass with a fresh observation_sha256: {bumped_res[2]}")
    if bumped_res[3]["outcome"] != "passed":
        raise AssertionError(f"unrelated observation should remain passed: {bumped_res[3]}")


def test_unreachable_inventory_parity(xtask_path, fingerprints, tmpdir):
    unreachable_states = ("denied", "partial", "unknown", "unavailable", "disabled", "missing_root")
    rows = [
        make_obs(
            fingerprints,
            "sonarr.monitor",
            consumer=f"syn-inv-{state}",
            inventory=state,
        )
        for state in unreachable_states
    ]
    rows.append(
        make_obs(
            fingerprints,
            "sonarr.monitor",
            consumer="syn-inv-empty",
            inventory="empty",
        )
    )
    res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "06_inventory.json", rows))
    )
    for state, row in zip(unreachable_states, res):
        if (
            row["inventory"] != state
            or row["evidence"] != "unknown"
            or row["outcome"] != "unknown"
            or row["revision"] is not None
            or row["observation_sha256"] is not None
        ):
            raise AssertionError(f"unreachable inventory {state} was not rejected: {row}")
    empty_row = res[-1]
    if (
        empty_row["inventory"] != "empty"
        or empty_row["evidence"] != "fixture"
        or empty_row["outcome"] != "unknown"
        or empty_row["revision"] != "synthetic-rev-1"
        or empty_row["observation_sha256"] is not None
    ):
        raise AssertionError(f"empty inventory must keep evidence/revision but unknown outcome: {empty_row}")


def test_backup_noop_and_restore_rejection_parity(xtask_path, fingerprints, tmpdir):
    cases = [
        (
            "noop",
            "sonarr.v3.command.backup",
            {"before_sha256": HASH_A, "after_sha256": HASH_A, "source_sha256": HASH_B, "restored_sha256": HASH_B},
            "failed",
        ),
        (
            "mismatched-restore",
            "radarr.v3.command.backup",
            {"before_sha256": None, "after_sha256": HASH_A, "source_sha256": HASH_B, "restored_sha256": HASH_C},
            "failed",
        ),
        (
            "null-restore",
            "sonarr.v3.command.backup",
            {"before_sha256": None, "after_sha256": HASH_A, "source_sha256": HASH_B, "restored_sha256": None},
            "failed",
        ),
        (
            "null-after",
            "radarr.v3.command.backup",
            {"before_sha256": None, "after_sha256": None, "source_sha256": HASH_B, "restored_sha256": HASH_B},
            "failed",
        ),
        (
            "missing-restore-field",
            "sonarr.v3.command.backup",
            {"before_sha256": None, "after_sha256": HASH_A, "source_sha256": HASH_B},
            "unknown",
        ),
        (
            "missing-backup-object",
            "radarr.v3.command.backup",
            None,
            "unknown",
        ),
    ]
    rows = []
    for label, key, proof, _ in cases:
        extra = {"backup": proof} if proof is not None else {}
        rows.append(make_obs(fingerprints, key, consumer=f"syn-backup-{label}", **extra))
    res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "07_backup_rejections.json", rows))
    )
    for (label, _, _, expected_outcome), row in zip(cases, res):
        if row["outcome"] != expected_outcome or row["observation_sha256"] is not None:
            raise AssertionError(
                f"backup case {label} expected outcome={expected_outcome} without sha256, got {row}"
            )


def test_no_false_qualified_label_parity(xtask_path, fingerprints, tmpdir):
    cases = [
        ("observed-passed", {"evidence": "observed", "outcome": "passed"}, "observed"),
        ("stale-fingerprint", {"fingerprint": HASH_D}, "unknown"),
        ("version-drift", {"version": "synthetic-v2", "tested_version": "synthetic-v1"}, "unknown"),
        ("digest-drift", {"inputs_digest": "synthetic-digest-2", "tested_inputs_digest": "synthetic-digest-1"}, "unknown"),
        ("missing-revision", {"verified_revision": None}, "unknown"),
    ]
    rows = [
        make_obs(fingerprints, "seerr.fulfillment", consumer=f"syn-qual-{label}", **overrides)
        for label, overrides, _ in cases
    ]
    res = assert_observation_parity(
        *evaluate_both(xtask_path, write_overlay(tmpdir, "08_no_false_qualified.json", rows))
    )
    for (label, _, expected_evidence), row in zip(cases, res):
        if (
            row["outcome"] != "unknown"
            or row["evidence"] != expected_evidence
            or row["observation_sha256"] is not None
        ):
            raise AssertionError(
                f"false qualified label guard failed for {label}: expected evidence={expected_evidence}, outcome=unknown, got {row}"
            )
        if expected_evidence == "unknown" and row["revision"] is not None:
            raise AssertionError(f"invalidated row {label} must clear revision: {row}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--xtask",
        type=Path,
        required=True,
        help="Path to already-built xtask executable (no cargo build/run)",
    )
    opts = parser.parse_args()
    xtask_path = opts.xtask.resolve()
    if not xtask_path.is_file() or not os.access(xtask_path, os.X_OK):
        parser.error(f"--xtask must point to an executable file: {xtask_path}")

    with tempfile.TemporaryDirectory(prefix="monarr-p00c-synthetic-") as tmpdir:
        if Path(tmpdir).resolve().is_relative_to(ROOT):
            raise RuntimeError(f"temporary directory must be outside checkout: {tmpdir}")
        fingerprints = test_baseline_inventory_parity(xtask_path)
        print("[SYNTHETIC P00-C] PASS test_baseline_inventory_parity")
        chain = test_positive_evidence_and_dependency_chain_parity(xtask_path, fingerprints, tmpdir)
        print("[SYNTHETIC P00-C] PASS test_positive_evidence_and_dependency_chain_parity")
        test_stale_digest_transitive_rejection_parity(xtask_path, tmpdir, chain)
        print("[SYNTHETIC P00-C] PASS test_stale_digest_transitive_rejection_parity")
        test_unreachable_inventory_parity(xtask_path, fingerprints, tmpdir)
        print("[SYNTHETIC P00-C] PASS test_unreachable_inventory_parity")
        test_backup_noop_and_restore_rejection_parity(xtask_path, fingerprints, tmpdir)
        print("[SYNTHETIC P00-C] PASS test_backup_noop_and_restore_rejection_parity")
        test_no_false_qualified_label_parity(xtask_path, fingerprints, tmpdir)
        print("[SYNTHETIC P00-C] PASS test_no_false_qualified_label_parity")


if __name__ == "__main__":
    main()
