#!/usr/bin/env python3
"""Offline black-box rehearsal for `xtask check-installation`.

Stdlib-only harness that derives real offline SHA-256 digests for Cargo.lock,
the UI lock/bundle, and an explicit local binary, generates clearly identified
synthetic installation manifests in a private TemporaryDirectory outside the
checkout, invokes an explicit local `xtask` executable, and verifies no-authority
hold/refusal behavior without reading real user configuration or credentials.
"""

from __future__ import annotations

import argparse
import contextlib
import copy
import csv
import hashlib
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

try:
    from scripts.installation_profile_startup import run_isolated_startup_check
except ImportError:
    from installation_profile_startup import run_isolated_startup_check

SYNTHETIC_INSTANCE_ID = "synthetic-rehearsal-01"
SYNTHETIC_REVISION = "synthetic-rev-001"
SYNTHETIC_PROFILE = "synthetic-rehearsal"

DEFAULT_SYNTHETIC_WORKFLOW_FINGERPRINTS = {
    "sonarr.monitor": "e" * 64,
    "sabnzbd.native": "f" * 64,
}

UI_ASSET_CANDIDATES = (
    "index.html",
    "monarr_ui.css",
    "monarr_ui.js",
    "monarr_ui_bg.wasm",
    "monarr_boot.js",
    "globe.min.js",
    "monarr_globe.js",
    "monarr_globe_bg.wasm",
)


def sha256_file(path: Path) -> str:
    """Return lowercase hex SHA-256 digest for a regular file."""
    if not path.is_file():
        raise ValueError(f"expected regular file for digest: {path}")
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while chunk := fh.read(65536):
            h.update(chunk)
    return h.hexdigest()


def validate_executable(path: Path, label: str) -> Path:
    """Resolve and validate an explicit local executable path."""
    resolved = path.resolve()
    if not resolved.is_file():
        raise ValueError(f"{label} is not a regular file: {path}")
    if not os.access(resolved, os.X_OK):
        raise ValueError(f"{label} is not executable: {path}")
    return resolved


def resolve_workflows_csv(repo_root: Path) -> Path:
    """Locate canonical workflows.csv within the checkout."""
    for rel in (
        Path("docs/arr-rebuild/evidence/workflows.csv"),
        Path("docs/arr-rebuild/workflows.csv"),
    ):
        candidate = repo_root / rel
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        "canonical workflows.csv not found under docs/arr-rebuild/evidence/ or docs/arr-rebuild/"
    )


def load_canonical_workflow_ids(csv_path: Path) -> set[str]:
    """Load non-web canonical workflow keys from workflows.csv."""
    ids: set[str] = set()
    with csv_path.open("r", encoding="utf-8", newline="") as fh:
        reader = csv.DictReader(fh)
        for row in reader:
            key = (row.get("key") or "").strip()
            owner = (row.get("owner") or "").strip()
            if key and owner != "web":
                ids.add(key)
    if not ids:
        raise ValueError(f"no canonical workflow IDs loaded from {csv_path}")
    return ids


def derive_offline_digests(repo_root: Path, binary_path: Path) -> dict[str, object]:
    """Derive real offline SHA-256 digests from Cargo.lock, UI lock/dist, and binary."""
    cargo_lock = sha256_file(repo_root / "Cargo.lock")
    ui_lock = sha256_file(repo_root / "crates/monarr-ui/Cargo.lock")
    binary_sha = sha256_file(binary_path)

    dist_dir = repo_root / "crates/monarr-web/src/ui/dist"
    assets: dict[str, str] = {}
    for name in UI_ASSET_CANDIDATES:
        asset_path = dist_dir / name
        if asset_path.is_file():
            assets[name] = sha256_file(asset_path)
    if not assets:
        raise FileNotFoundError(f"no UI dist assets found in {dist_dir}")

    bundle_hasher = hashlib.sha256()
    for name in sorted(assets):
        bundle_hasher.update(f"{name}:{assets[name]}\n".encode("utf-8"))

    return {
        "cargo_lock_sha256": cargo_lock,
        "binary_sha256": binary_sha,
        "ui_lock_sha256": ui_lock,
        "ui_bundle_sha256": bundle_hasher.hexdigest(),
        "ui_assets": assets,
    }


def build_synthetic_manifest(
    digests: dict[str, object], canonical_ids: set[str]
) -> dict[str, object]:
    """Construct a baseline synthetic redacted installation manifest."""
    required_ids = ("sonarr.monitor", "sabnzbd.native")
    missing = [wf for wf in required_ids if wf not in canonical_ids]
    if missing:
        raise ValueError(f"canonical workflows.csv missing expected IDs: {missing}")

    return {
        "schema": "monarr.installation.v1",
        "redacted": True,
        "instance_id": SYNTHETIC_INSTANCE_ID,
        "build": {
            "revision": SYNTHETIC_REVISION,
            "profile": SYNTHETIC_PROFILE,
            "features": ["media-tv", "usenet", "web"],
            "lock_sha256": digests["cargo_lock_sha256"],
            "image_digest": f"sha256:{digests['binary_sha256']}",
            "schema_version": "17",
        },
        "ui": {
            "lock_sha256": digests["ui_lock_sha256"],
            "bundle_sha256": digests["ui_bundle_sha256"],
            "assets": digests["ui_assets"],
            "verified": True,
        },
        "modules": [
            {
                "name": "media-tv",
                "feature": "media-tv",
                "enabled": True,
                "version": "0.1.0-synthetic",
                "account": "synthetic_svc_monarr",
                "verified": True,
            },
            {
                "name": "usenet",
                "feature": "usenet",
                "enabled": True,
                "version": "0.1.0-synthetic",
                "account": "synthetic_svc_usenet",
                "verified": True,
            },
        ],
        # Synthetic historical profile for the disabled-dependency rehearsal.
        # Current Monarr repairs in Rust and never requires a PATH entry for PAR2.
        "helpers": [
            {
                "name": "par2",
                "enabled": True,
                "version": "0.8.1-synthetic",
                "sha256": digests["binary_sha256"],
                "verified": True,
            }
        ],
        "mounts": [
            {
                "role": "config",
                "fs_type": "ext4",
                "ownership": "synthetic_svc_monarr",
                "verified": True,
            },
            {
                "role": "sqlite_db",
                "fs_type": "ext4",
                "ownership": "synthetic_svc_monarr",
                "verified": True,
            },
        ],
        "budgets": {
            "max_interruption_seconds": 30,
            "max_data_loss_seconds": 0,
            "max_memory_mb": 2048,
            "max_scratch_mb": 10240,
            "max_concurrent_jobs": 4,
        },
        "required_workflows": [
            {
                "id": "sonarr.monitor",
                "ownership": "native",
                "fallback_policy": "none",
                "depends_on_modules": ["media-tv"],
                "depends_on_helpers": [],
                "requires_ui": True,
                "verified": True,
            },
            {
                "id": "sabnzbd.native",
                "ownership": "native",
                "fallback_policy": "hold",
                "depends_on_modules": ["usenet"],
                "depends_on_helpers": ["par2"],
                "requires_ui": False,
                "verified": True,
            },
        ],
    }


def write_private_manifest(directory: Path, name: str, payload: dict[str, object]) -> Path:
    """Write a JSON manifest with 0600 permissions inside a private temp dir."""
    target = directory / name
    fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2)
            fh.write("\n")
    except Exception:
        os.chmod(target, 0o600)
        raise
    return target


def invoke_check_installation(
    xtask_path: Path, repo_root: Path, manifest_path: Path
) -> tuple[int, dict[str, object] | None, str]:
    """Run `xtask check-installation <manifest>` offline without shell execution."""
    proc = subprocess.run(
        [str(xtask_path), "check-installation", str(manifest_path)],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        check=False,
    )
    parsed = None
    if proc.returncode == 0:
        parsed = json.loads(proc.stdout)
    return proc.returncode, parsed, proc.stderr.strip()


def summarize_workflows(report: dict[str, object]) -> list[dict[str, object]]:
    """Extract concise workflow status and exact hold IDs."""
    return [
        {
            "id": wf.get("id"),
            "status": wf.get("status"),
            "holds": list(wf.get("holds") or []),
        }
        for wf in (report.get("workflows") or [])
    ]


def check_no_qualification_claim(report: dict[str, object]) -> bool:
    """Return True only if report explicitly disclaims qualification."""
    return (
        report.get("evidence_intake_only") is True
        and report.get("qualification_claim") is False
    )


def check_no_output_leakage(report: dict[str, object]) -> bool:
    """Return True only if report leaks no synthetic accounts or cutover/retire authority."""
    sanitized = copy.deepcopy(report)
    if isinstance(sanitized, dict):
        local_decision = sanitized.get("local_decision")
        if (
            isinstance(local_decision, dict)
            and local_decision.get("retirement_authorized") is False
        ):
            local_decision.pop("retirement_authorized", None)
    serialized = json.dumps(sanitized, sort_keys=True).lower()
    forbidden_tokens = (
        "synthetic_svc_monarr",
        "synthetic_svc_usenet",
        "cutover",
        "retire",
    )
    return not any(token in serialized for token in forbidden_tokens)


def validate_local_decision(report: dict[str, object]) -> bool:
    """Strictly validate local_decision schema, holds, and no-authority booleans."""
    decision = report.get("local_decision")
    if not isinstance(decision, dict):
        return False

    expected_keys = {
        "action",
        "live_switch_authorized",
        "retirement_authorized",
        "references_source",
        "boot_proof",
        "live_actions_or_proposals",
        "blocked_workflows",
        "return_points",
    }
    if set(decision.keys()) != expected_keys:
        return False

    for bool_key in (
        "retirement_authorized",
        "live_switch_authorized",
        "boot_proof",
        "live_actions_or_proposals",
    ):
        if decision.get(bool_key) is not False:
            return False

    if decision.get("references_source") != "declared_inputs":
        return False

    workflows = report.get("workflows")
    if not isinstance(workflows, list):
        return False
    held_workflows = sorted(
        wf["id"]
        for wf in workflows
        if isinstance(wf, dict)
        and wf.get("status") == "held"
        and isinstance(wf.get("id"), str)
    )
    blocked = decision.get("blocked_workflows")
    if not isinstance(blocked, list) or not all(isinstance(w, str) for w in blocked):
        return False
    if blocked != held_workflows:
        return False

    has_graph = isinstance(report.get("ownership_graph"), dict)
    has_holds = (
        report.get("safety_hold") is not False
        or bool(report.get("installation_holds"))
        or bool(held_workflows)
    )
    expected_action = "shadow_only" if (has_graph and not has_holds) else "retain"
    if decision.get("action") != expected_action:
        return False

    return_points = decision.get("return_points")
    if not isinstance(return_points, list):
        return False
    if not has_graph and return_points != []:
        return False
    expected_rp_keys = {"owner_id", "workflow_id", "reference"}
    for rp in return_points:
        if not isinstance(rp, dict) or set(rp.keys()) != expected_rp_keys:
            return False
        owner_id = rp.get("owner_id")
        wf_id = rp.get("workflow_id")
        ref = rp.get("reference")
        if not isinstance(owner_id, str) or not owner_id.strip():
            return False
        if wf_id is not None and not isinstance(wf_id, str):
            return False
        if ref is not None and not isinstance(ref, str):
            return False

    return True


def load_canonical_workflow_fingerprints(
    xtask_path: Path, repo_root: Path
) -> dict[str, str]:
    """Load canonical workflow fingerprints via `xtask coverage --json`, with synthetic fallback."""
    proc = subprocess.run(
        [str(xtask_path), "coverage", "--json"],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            payload = json.loads(proc.stdout)
        except json.JSONDecodeError:
            payload = None
        if isinstance(payload, dict) and isinstance(payload.get("capabilities"), list):
            fps: dict[str, str] = {}
            for cap in payload["capabilities"]:
                if not isinstance(cap, dict):
                    continue
                key = cap.get("key")
                fp = cap.get("fingerprint")
                if (
                    isinstance(key, str)
                    and isinstance(fp, str)
                    and len(fp) == 64
                    and all(c in "0123456789abcdef" for c in fp)
                ):
                    fps[key] = fp
            if all(k in fps for k in DEFAULT_SYNTHETIC_WORKFLOW_FINGERPRINTS):
                return fps
    return dict(DEFAULT_SYNTHETIC_WORKFLOW_FINGERPRINTS)


def build_synthetic_ownership_graph(
    workflow_fingerprints: dict[str, str] | None = None,
) -> dict[str, object]:
    """Construct a valid synthetic ownership_graph over known synthetic components."""
    fps = workflow_fingerprints or DEFAULT_SYNTHETIC_WORKFLOW_FINGERPRINTS
    sonarr_fp = fps["sonarr.monitor"]
    sabnzbd_fp = fps["sabnzbd.native"]
    return {
        "strict": True,
        "owners": [
            {
                "id": "sonarr.monitor",
                "kind": "workflow",
                "scope": "media",
                "component_type": "module",
                "component": "media-tv",
                "return_point": "sonarr.monitor.return",
                "fingerprint": sonarr_fp,
                "verified": True,
            },
            {
                "id": "sabnzbd.native",
                "kind": "workflow",
                "scope": "usenet",
                "component_type": "module",
                "component": "usenet",
                "return_point": "sabnzbd.native.return",
                "fingerprint": sabnzbd_fp,
                "verified": True,
            },
            {
                "id": "par2.repair",
                "kind": "action",
                "scope": "usenet",
                "component_type": "helper",
                "component": "par2",
                "workflow_id": "sabnzbd.native",
                "return_point": "sabnzbd.native.return",
                "verified": True,
            },
        ],
        "consumers": [
            {
                "id": "consumer.media.v1",
                "version": "1.0.0",
                "component_type": "ui",
                "component": "ui",
                "consumes": ["sonarr.monitor"],
                "fingerprint": sonarr_fp,
                "verified": True,
            }
        ],
        "dependencies": [
            {"from": "sabnzbd.native", "to": "par2.repair", "kind": "action"},
            {"from": "sonarr.monitor", "to": "sabnzbd.native", "kind": "workflow"},
        ],
    }


def run_rehearsal(
    xtask_path: Path, binary_path: Path, repo_root: Path
) -> tuple[bool, dict[str, object]]:
    """Execute all offline black-box installation profile rehearsal scenarios."""
    xtask_bin = validate_executable(xtask_path, "--xtask")
    monarr_bin = validate_executable(binary_path, "--binary")
    repo_root = repo_root.resolve()

    canonical_ids = load_canonical_workflow_ids(resolve_workflows_csv(repo_root))
    if "lidarr.album" not in canonical_ids:
        raise ValueError("canonical workflows.csv missing lidarr.album")

    digests = derive_offline_digests(repo_root, monarr_bin)
    baseline = build_synthetic_manifest(digests, canonical_ids)
    workflow_fingerprints = load_canonical_workflow_fingerprints(xtask_bin, repo_root)

    scenarios: list[dict[str, object]] = []
    all_ok = True
    false_qualification_seen = False

    with tempfile.TemporaryDirectory(prefix="monarr-install-rehearsal-") as raw_dir:
        tmpdir = Path(raw_dir).resolve()
        os.chmod(tmpdir, 0o700)
        if tmpdir == repo_root or repo_root in tmpdir.parents:
            raise RuntimeError(
                f"TemporaryDirectory must be outside checkout, got {tmpdir}"
            )
        mode = stat.S_IMODE(tmpdir.stat().st_mode)
        if mode != 0o700:
            raise RuntimeError(f"failed to enforce 0700 perms on {tmpdir}: {oct(mode)}")

        # 1. Baseline synthetic ready profile
        p_ok = write_private_manifest(tmpdir, "01_baseline_ready.json", baseline)
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_ok)
        no_qual = out is not None and check_no_qualification_claim(out)
        valid_decision = out is not None and validate_local_decision(out)
        no_leak = out is not None and check_no_output_leakage(out)
        if out is not None and out.get("qualification_claim") is True:
            false_qualification_seen = True
        wfs = summarize_workflows(out) if out else []
        passed = (
            rc == 0
            and no_qual
            and valid_decision
            and no_leak
            and out is not None
            and out.get("safety_hold") is False
            and out.get("installation_holds") == []
            and wfs
            == [
                {"id": "sonarr.monitor", "status": "ready", "holds": []},
                {"id": "sabnzbd.native", "status": "ready", "holds": []},
            ]
        )
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "baseline_ready",
                "passed": passed,
                "exit_code": rc,
                "safety_hold": out.get("safety_hold") if out else None,
                "installation_holds": out.get("installation_holds") if out else None,
                "local_decision_valid": valid_decision,
                "no_output_leakage": no_leak,
                "workflows": wfs,
                "error": err or None,
            }
        )

        # 2. Disabled helper hold isolated to one dependency, preserving unrelated
        disabled_helper = copy.deepcopy(baseline)
        disabled_helper["helpers"][0]["enabled"] = False
        p_helper = write_private_manifest(
            tmpdir, "02_disabled_helper.json", disabled_helper
        )
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_helper)
        no_qual = out is not None and check_no_qualification_claim(out)
        valid_decision = out is not None and validate_local_decision(out)
        no_leak = out is not None and check_no_output_leakage(out)
        if out is not None and out.get("qualification_claim") is True:
            false_qualification_seen = True
        wfs = summarize_workflows(out) if out else []
        passed = (
            rc == 0
            and no_qual
            and valid_decision
            and no_leak
            and out is not None
            and out.get("safety_hold") is True
            and out.get("installation_holds") == []
            and wfs
            == [
                {"id": "sonarr.monitor", "status": "ready", "holds": []},
                {
                    "id": "sabnzbd.native",
                    "status": "held",
                    "holds": ["disabled_helper:par2"],
                },
            ]
        )
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "disabled_helper_isolated",
                "passed": passed,
                "exit_code": rc,
                "unrelated_preserved": any(
                    w["id"] == "sonarr.monitor" and w["status"] == "ready" for w in wfs
                ),
                "safety_hold": out.get("safety_hold") if out else None,
                "installation_holds": out.get("installation_holds") if out else None,
                "local_decision_valid": valid_decision,
                "no_output_leakage": no_leak,
                "workflows": wfs,
                "error": err or None,
            }
        )

        # 3. Unsupported module + network SQLite path kept on hold
        mod_and_nfs = copy.deepcopy(baseline)
        mod_and_nfs["modules"].append(
            {
                "name": "unsupported-module",
                "feature": "unsupported-module",
                "enabled": False,
                "verified": False,
            }
        )
        mod_and_nfs["mounts"][1]["fs_type"] = "nfs"
        mod_and_nfs["required_workflows"].append(
            {
                "id": "lidarr.album",
                "ownership": "native",
                "fallback_policy": "hold",
                "depends_on_modules": ["unsupported-module"],
                "depends_on_helpers": [],
                "requires_ui": False,
                "verified": True,
            }
        )
        p_mod_nfs = write_private_manifest(
            tmpdir, "03_unsupported_module_nfs_sqlite.json", mod_and_nfs
        )
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_mod_nfs)
        no_qual = out is not None and check_no_qualification_claim(out)
        valid_decision = out is not None and validate_local_decision(out)
        no_leak = out is not None and check_no_output_leakage(out)
        if out is not None and out.get("qualification_claim") is True:
            false_qualification_seen = True
        wfs = summarize_workflows(out) if out else []
        passed = (
            rc == 0
            and no_qual
            and valid_decision
            and no_leak
            and out is not None
            and out.get("safety_hold") is True
            and out.get("installation_holds") == ["sqlite_on_network_share"]
            and wfs
            == [
                {
                    "id": "sonarr.monitor",
                    "status": "held",
                    "holds": ["sqlite_on_network_share"],
                },
                {
                    "id": "sabnzbd.native",
                    "status": "held",
                    "holds": ["sqlite_on_network_share"],
                },
                {
                    "id": "lidarr.album",
                    "status": "held",
                    "holds": [
                        "disabled_module:unsupported-module",
                        "sqlite_on_network_share",
                    ],
                },
            ]
        )
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "unsupported_module_and_network_sqlite_hold",
                "passed": passed,
                "exit_code": rc,
                "safety_hold": out.get("safety_hold") if out else None,
                "installation_holds": out.get("installation_holds") if out else None,
                "local_decision_valid": valid_decision,
                "no_output_leakage": no_leak,
                "workflows": wfs,
                "error": err or None,
            }
        )

        # 4. Invalid mixed identity refused
        mixed_id = copy.deepcopy(baseline)
        mixed_id["helpers"][0]["instance_id"] = "synthetic-other-instance"
        p_mixed = write_private_manifest(tmpdir, "04_mixed_identity.json", mixed_id)
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_mixed)
        passed = rc != 0 and out is None
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "invalid_mixed_identity_refused",
                "passed": passed,
                "exit_code": rc,
                "refused": rc != 0,
                "error": err or None,
            }
        )

        # 5. Secret field refused
        secret_field = copy.deepcopy(baseline)
        secret_field["api_key"] = "synthetic-redacted-placeholder"
        p_secret = write_private_manifest(tmpdir, "05_secret_field.json", secret_field)
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_secret)
        passed = rc != 0 and out is None
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "secret_field_refused",
                "passed": passed,
                "exit_code": rc,
                "refused": rc != 0,
                "error": err or None,
            }
        )

        # 6. Valid ownership_graph over known synthetic components
        og_base = copy.deepcopy(baseline)
        og_base["required_workflows"][0]["fingerprint"] = workflow_fingerprints[
            "sonarr.monitor"
        ]
        og_base["required_workflows"][1]["fingerprint"] = workflow_fingerprints[
            "sabnzbd.native"
        ]
        og_base["ownership_graph"] = build_synthetic_ownership_graph(
            workflow_fingerprints
        )
        p_og_valid = write_private_manifest(
            tmpdir, "06_ownership_graph_valid.json", og_base
        )
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_og_valid)
        no_qual = out is not None and check_no_qualification_claim(out)
        valid_decision = out is not None and validate_local_decision(out)
        no_leak = out is not None and check_no_output_leakage(out)
        if out is not None and out.get("qualification_claim") is True:
            false_qualification_seen = True
        wfs = summarize_workflows(out) if out else []
        og_out = out.get("ownership_graph") if out else None
        passed = (
            rc == 0
            and no_qual
            and valid_decision
            and no_leak
            and out is not None
            and out.get("safety_hold") is False
            and out.get("installation_holds") == []
            and og_out
            == {
                "strict": True,
                "owner_count": 3,
                "consumer_count": 1,
                "dependency_count": 2,
                "status": "ready",
                "holds": [],
            }
            and wfs
            == [
                {"id": "sonarr.monitor", "status": "ready", "holds": []},
                {"id": "sabnzbd.native", "status": "ready", "holds": []},
            ]
        )
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "ownership_graph_valid_ready",
                "passed": passed,
                "exit_code": rc,
                "safety_hold": out.get("safety_hold") if out else None,
                "ownership_graph_status": og_out.get("status") if og_out else None,
                "local_decision_valid": valid_decision,
                "no_output_leakage": no_leak,
                "workflows": wfs,
                "error": err or None,
            }
        )

        # 7. Invalid ownership_graph dependency cycle refused
        og_cycle = copy.deepcopy(og_base)
        og_cycle["ownership_graph"]["dependencies"].append(
            {"from": "par2.repair", "to": "sabnzbd.native", "kind": "return"}
        )
        p_og_cycle = write_private_manifest(
            tmpdir, "07_ownership_graph_cycle.json", og_cycle
        )
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_og_cycle)
        no_leak = check_no_output_leakage({"error": err})
        passed = rc != 0 and out is None and no_leak
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "ownership_graph_dependency_cycle_refused",
                "passed": passed,
                "exit_code": rc,
                "refused": rc != 0,
                "no_output_leakage": no_leak,
                "error": err or None,
            }
        )

        # 8. Unknown owner, duplicate owner, missing return point, stale/missing fingerprints
        sonarr_held_sabnzbd_ready = lambda holds: [
            {"id": "sonarr.monitor", "status": "held", "holds": holds},
            {"id": "sabnzbd.native", "status": "ready", "holds": []},
        ]
        both_held = lambda holds: [
            {"id": "sonarr.monitor", "status": "held", "holds": holds},
            {"id": "sabnzbd.native", "status": "held", "holds": holds},
        ]
        og_hold_cases = [
            (
                "08_ownership_graph_unknown_owner.json",
                "ownership_graph_unknown_owner_held",
                ["ownership_unknown_workflow:unknown.owner"],
                both_held,
                lambda og: og["owners"].append(
                    {
                        "id": "unknown.owner",
                        "kind": "workflow",
                        "scope": "media",
                        "component_type": "module",
                        "component": "media-tv",
                        "return_point": "unknown.owner.return",
                        "fingerprint": workflow_fingerprints["sonarr.monitor"],
                        "verified": True,
                    }
                ),
            ),
            (
                "09_ownership_graph_duplicate_owner.json",
                "ownership_graph_duplicate_owner_held",
                ["ownership_duplicate_owner:sonarr.monitor"],
                both_held,
                lambda og: og["owners"].append(copy.deepcopy(og["owners"][0])),
            ),
            (
                "10_ownership_graph_missing_return_point.json",
                "ownership_graph_missing_return_point_held",
                ["ownership_missing_return_point:sonarr.monitor"],
                sonarr_held_sabnzbd_ready,
                lambda og: og["owners"][0].pop("return_point", None),
            ),
            (
                "11_ownership_graph_stale_fingerprint.json",
                "ownership_graph_stale_fingerprint_held",
                [
                    "ownership_stale_consumer_fingerprint:consumer.media.v1",
                    "ownership_stale_fingerprint:sonarr.monitor",
                ],
                sonarr_held_sabnzbd_ready,
                lambda og: og["owners"][0].__setitem__("fingerprint", "0" * 64),
            ),
            (
                "12_ownership_graph_missing_fingerprint.json",
                "ownership_graph_missing_fingerprint_held",
                ["ownership_missing_fingerprint:sonarr.monitor"],
                sonarr_held_sabnzbd_ready,
                lambda og: og["owners"][0].pop("fingerprint", None),
            ),
            (
                "13_ownership_graph_missing_consumer_fingerprint.json",
                "ownership_graph_missing_consumer_fingerprint_held",
                ["ownership_missing_consumer_fingerprint:consumer.media.v1"],
                sonarr_held_sabnzbd_ready,
                lambda og: og["consumers"][0].pop("fingerprint", None),
            ),
        ]
        for (
            filename,
            scenario_name,
            expected_holds,
            expected_workflows_fn,
            mutator,
        ) in og_hold_cases:
            og_case = copy.deepcopy(og_base)
            mutator(og_case["ownership_graph"])
            p_case = write_private_manifest(tmpdir, filename, og_case)
            rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_case)
            no_qual = out is not None and check_no_qualification_claim(out)
            valid_decision = out is not None and validate_local_decision(out)
            no_leak = out is not None and check_no_output_leakage(out)
            if out is not None and out.get("qualification_claim") is True:
                false_qualification_seen = True
            wfs = summarize_workflows(out) if out else []
            og_out = out.get("ownership_graph") if out else None
            sorted_holds = sorted(expected_holds)
            passed = (
                rc == 0
                and no_qual
                and valid_decision
                and no_leak
                and out is not None
                and out.get("safety_hold") is True
                and out.get("installation_holds") == sorted_holds
                and og_out is not None
                and og_out.get("status") == "held"
                and og_out.get("holds") == sorted_holds
                and wfs == expected_workflows_fn(sorted_holds)
            )
            all_ok &= passed
            scenarios.append(
                {
                    "scenario": scenario_name,
                    "passed": passed,
                    "exit_code": rc,
                    "safety_hold": out.get("safety_hold") if out else None,
                    "ownership_graph_status": og_out.get("status") if og_out else None,
                    "ownership_graph_holds": og_out.get("holds") if og_out else None,
                    "local_decision_valid": valid_decision,
                    "no_output_leakage": no_leak,
                    "workflows": wfs,
                    "error": err or None,
                }
            )

        # 9. Disabling upstream helper blocks it and downstream only, not disconnected component
        og_helper_scoped = copy.deepcopy(og_base)
        og_helper_scoped["build"]["features"].append("media-audio")
        og_helper_scoped["modules"].append(
            {
                "name": "media-audio",
                "feature": "media-audio",
                "enabled": True,
                "version": "0.1.0-synthetic",
                "account": "synthetic_svc_monarr",
                "verified": True,
            }
        )
        lidarr_fp = workflow_fingerprints.get("lidarr.album", "a" * 64)
        og_helper_scoped["required_workflows"].append(
            {
                "id": "lidarr.album",
                "ownership": "native",
                "fallback_policy": "hold",
                "depends_on_modules": ["media-audio"],
                "depends_on_helpers": [],
                "requires_ui": False,
                "verified": True,
                "fingerprint": lidarr_fp,
            }
        )
        og_helper_scoped["ownership_graph"]["owners"].append(
            {
                "id": "lidarr.album",
                "kind": "workflow",
                "scope": "audio",
                "component_type": "module",
                "component": "media-audio",
                "return_point": "lidarr.album.return",
                "fingerprint": lidarr_fp,
                "verified": True,
            }
        )
        og_helper_scoped["helpers"][0]["enabled"] = False
        p_og_helper = write_private_manifest(
            tmpdir, "14_ownership_graph_disabled_upstream_helper.json", og_helper_scoped
        )
        rc, out, err = invoke_check_installation(xtask_bin, repo_root, p_og_helper)
        no_qual = out is not None and check_no_qualification_claim(out)
        valid_decision = out is not None and validate_local_decision(out)
        no_leak = out is not None and check_no_output_leakage(out)
        if out is not None and out.get("qualification_claim") is True:
            false_qualification_seen = True
        wfs = summarize_workflows(out) if out else []
        og_out = out.get("ownership_graph") if out else None
        expected_og_holds = ["ownership_disabled_component:par2.repair"]
        passed = (
            rc == 0
            and no_qual
            and valid_decision
            and no_leak
            and out is not None
            and out.get("safety_hold") is True
            and out.get("installation_holds") == expected_og_holds
            and og_out
            == {
                "strict": True,
                "owner_count": 4,
                "consumer_count": 1,
                "dependency_count": 2,
                "status": "held",
                "holds": expected_og_holds,
            }
            and wfs
            == [
                {
                    "id": "sonarr.monitor",
                    "status": "held",
                    "holds": ["ownership_disabled_component:par2.repair"],
                },
                {
                    "id": "sabnzbd.native",
                    "status": "held",
                    "holds": [
                        "disabled_helper:par2",
                        "ownership_disabled_component:par2.repair",
                    ],
                },
                {"id": "lidarr.album", "status": "ready", "holds": []},
            ]
        )
        all_ok &= passed
        scenarios.append(
            {
                "scenario": "ownership_graph_disabled_upstream_helper_scoped",
                "passed": passed,
                "exit_code": rc,
                "safety_hold": out.get("safety_hold") if out else None,
                "ownership_graph_status": og_out.get("status") if og_out else None,
                "ownership_graph_holds": og_out.get("holds") if og_out else None,
                "local_decision_valid": valid_decision,
                "no_output_leakage": no_leak,
                "workflows": wfs,
                "error": err or None,
            }
        )

    summary = {
        "rehearsal": "monarr.installation_profile.offline_black_box.v1",
        "synthetic_inputs": True,
        "authority": "none",
        "evidence_intake_only": True,
        "qualification_claim": False,
        "false_qualification_reported": false_qualification_seen,
        "all_passed": all_ok and not false_qualification_seen,
        "scenarios": scenarios,
    }
    return bool(summary["all_passed"]), summary


class InstallationProfileRehearsalTests(unittest.TestCase):
    """Focused stdlib regressions for offline installation profile rehearsal."""

    def test_rehearsal_with_stub_xtask_verifies_holds_refusals_and_false_qualification(
        self,
    ) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        stub_script = (
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            "from collections import deque\n"
            "canonical_fps = {'sonarr.monitor': 'e' * 64, 'sabnzbd.native': 'f' * 64, 'lidarr.album': 'a' * 64}\n"
            "if len(sys.argv) >= 2 and sys.argv[1] == 'coverage':\n"
            "    print(json.dumps({'capabilities': [{'key': k, 'fingerprint': v} for k, v in canonical_fps.items()]}))\n"
            "    sys.exit(0)\n"
            "manifest = json.load(open(sys.argv[2], encoding='utf-8'))\n"
            "if 'api_key' in manifest:\n"
            "    sys.stderr.write('secret-like field api_key refused\\n')\n"
            "    sys.exit(1)\n"
            "for h in manifest.get('helpers', []):\n"
            "    if h.get('instance_id') and h['instance_id'] != manifest['instance_id']:\n"
            "        sys.stderr.write('ambiguous instance_id refused\\n')\n"
            "        sys.exit(1)\n"
            "inst_holds = []\n"
            "for m in manifest.get('mounts', []):\n"
            "    if m['role'] == 'sqlite_db' and m['fs_type'] == 'nfs':\n"
            "        inst_holds.append('sqlite_on_network_share')\n"
            "mods = {m['name']: m for m in manifest.get('modules', [])}\n"
            "helpers = {h['name']: h for h in manifest.get('helpers', [])}\n"
            "og = manifest.get('ownership_graph')\n"
            "og_out = None\n"
            "og_holds = []\n"
            "og_global_holds = []\n"
            "og_wf_holds = {}\n"
            "return_points_out = []\n"
            "base_inst_holds = list(inst_holds)\n"
            "if og is not None:\n"
            "    declared = {wf['id']: wf.get('fingerprint') for wf in manifest['required_workflows']}\n"
            "    seen_owners = set()\n"
            "    dup_owners = set()\n"
            "    owner_fps = {}\n"
            "    owner_to_wf = {}\n"
            "    owner_candidates = []\n"
            "    consumer_targets = {}\n"
            "    reverse_deps = {}\n"
            "    targeted = []\n"
            "    adj = {}\n"
            "    for owner in og.get('owners', []):\n"
            "        oid = owner['id']\n"
            "        kind = owner.get('kind')\n"
            "        ctype = owner.get('component_type')\n"
            "        comp = owner.get('component')\n"
            "        if ctype == 'helper' and comp in helpers and not helpers[comp]['enabled']:\n"
            "            h = f'ownership_disabled_component:{oid}'\n"
            "            og_holds.append(h)\n"
            "            targeted.append(('node', oid, h))\n"
            "        elif ctype == 'module' and comp in mods and not mods[comp]['enabled']:\n"
            "            h = f'ownership_disabled_component:{oid}'\n"
            "            og_holds.append(h)\n"
            "            targeted.append(('node', oid, h))\n"
            "        wf_ref = owner.get('workflow_id') or (oid if kind == 'workflow' else None)\n"
            "        if wf_ref and wf_ref not in declared:\n"
            "            h = f'ownership_unknown_workflow:{oid}'\n"
            "            og_holds.append(h)\n"
            "            targeted.append(('global', None, h))\n"
            "        elif wf_ref:\n"
            "            owner_to_wf[oid] = wf_ref\n"
            "        rp_raw = owner.get('return_point')\n"
            "        rp_clean = rp_raw.strip() if isinstance(rp_raw, str) and rp_raw.strip() else None\n"
            "        if not rp_clean:\n"
            "            h = f'ownership_missing_return_point:{oid}'\n"
            "            og_holds.append(h)\n"
            "            targeted.append(('node', oid, h))\n"
            "        fp = owner.get('fingerprint')\n"
            "        if fp:\n"
            "            if wf_ref in canonical_fps and fp != canonical_fps[wf_ref]:\n"
            "                h = f'ownership_stale_fingerprint:{oid}'\n"
            "                og_holds.append(h)\n"
            "                targeted.append(('node', oid, h))\n"
            "            elif declared.get(wf_ref) and fp != declared[wf_ref]:\n"
            "                h = f'ownership_stale_fingerprint:{oid}'\n"
            "                og_holds.append(h)\n"
            "                targeted.append(('node', oid, h))\n"
            "        elif kind == 'workflow':\n"
            "            h = f'ownership_missing_fingerprint:{oid}'\n"
            "            og_holds.append(h)\n"
            "            targeted.append(('node', oid, h))\n"
            "        if oid in seen_owners:\n"
            "            dup_owners.add(oid)\n"
            "            h = f'ownership_duplicate_owner:{oid}'\n"
            "            og_holds.append(h)\n"
            "            targeted.append(('global', None, h))\n"
            "        seen_owners.add(oid)\n"
            "        owner_fps[oid] = fp\n"
            "        owner_candidates.append((oid, owner_to_wf.get(oid), owner.get('verified') is True, rp_clean))\n"
            "    for consumer in og.get('consumers', []):\n"
            "        cid = consumer['id']\n"
            "        cfp = consumer.get('fingerprint')\n"
            "        if not cfp:\n"
            "            h = f'ownership_missing_consumer_fingerprint:{cid}'\n"
            "            og_holds.append(h)\n"
            "            targeted.append(('node', cid, h))\n"
            "        for target in consumer.get('consumes', []):\n"
            "            consumer_targets.setdefault(cid, []).append(target)\n"
            "            ofp = owner_fps.get(target)\n"
            "            if cfp and ofp and cfp != ofp:\n"
            "                h = f'ownership_stale_consumer_fingerprint:{cid}'\n"
            "                og_holds.append(h)\n"
            "                targeted.append(('node', cid, h))\n"
            "    for edge in og.get('dependencies', []):\n"
            "        adj.setdefault(edge['from'], []).append(edge['to'])\n"
            "        reverse_deps.setdefault(edge['to'], []).append(edge['from'])\n"
            "    state = {}\n"
            "    def dfs(node):\n"
            "        state[node] = 1\n"
            "        for nxt in adj.get(node, []):\n"
            "            if state.get(nxt) == 1:\n"
            "                sys.stderr.write('cycle detected in ownership_graph dependencies\\n')\n"
            "                sys.exit(1)\n"
            "            if state.get(nxt) is None:\n"
            "                dfs(nxt)\n"
            "        state[node] = 2\n"
            "    for n in list(adj):\n"
            "        if n not in state:\n"
            "            dfs(n)\n"
            "    node_holds = set()\n"
            "    for tkind, tid, hold in targeted:\n"
            "        if tkind == 'node':\n"
            "            node_holds.add(tid)\n"
            "        if tkind == 'global':\n"
            "            og_global_holds.append(hold)\n"
            "            continue\n"
            "        q = deque([tid])\n"
            "        vis = {tid}\n"
            "        aff = set()\n"
            "        while q:\n"
            "            u = q.popleft()\n"
            "            if u in declared:\n"
            "                aff.add(u)\n"
            "            if u in owner_to_wf:\n"
            "                w = owner_to_wf[u]\n"
            "                aff.add(w)\n"
            "                if w not in vis:\n"
            "                    vis.add(w)\n"
            "                    q.append(w)\n"
            "            for dep in reverse_deps.get(u, []):\n"
            "                if dep not in vis:\n"
            "                    vis.add(dep)\n"
            "                    q.append(dep)\n"
            "            for tgt in consumer_targets.get(u, []):\n"
            "                if tgt not in vis:\n"
            "                    vis.add(tgt)\n"
            "                    q.append(tgt)\n"
            "        if not aff:\n"
            "            og_global_holds.append(hold)\n"
            "        else:\n"
            "            for w in aff:\n"
            "                og_wf_holds.setdefault(w, set()).add(hold)\n"
            "    og_holds = sorted(set(og_holds))\n"
            "    og_global_holds = sorted(set(og_global_holds))\n"
            "    inst_holds = sorted(set(inst_holds + og_holds))\n"
            "    og_out = {\n"
            "        'strict': True,\n"
            "        'owner_count': len(og.get('owners', [])),\n"
            "        'consumer_count': len(og.get('consumers', [])),\n"
            "        'dependency_count': len(og.get('dependencies', [])),\n"
            "        'status': 'held' if og_holds else 'ready',\n"
            "        'holds': og_holds,\n"
            "    }\n"
            "    rp_map = {}\n"
            "    for oid, wf_id, owner_verified, rp_clean in owner_candidates:\n"
            "        applicable = owner_verified and (oid not in dup_owners) and (oid not in node_holds) and (wf_id is not None)\n"
            "        entry = {'owner_id': oid, 'workflow_id': wf_id, 'reference': rp_clean if applicable else None}\n"
            "        if oid in rp_map:\n"
            "            rp_map[oid]['reference'] = None\n"
            "            if rp_map[oid]['workflow_id'] != entry['workflow_id']:\n"
            "                rp_map[oid]['workflow_id'] = None\n"
            "        else:\n"
            "            rp_map[oid] = entry\n"
            "    return_points_out = [rp_map[k] for k in sorted(rp_map)]\n"
            "wfs = []\n"
            "any_hold = bool(inst_holds)\n"
            "for wf in manifest['required_workflows']:\n"
            "    holds = list(base_inst_holds) + list(og_global_holds) + sorted(og_wf_holds.get(wf['id'], set()))\n"
            "    for dep in wf.get('depends_on_modules', []):\n"
            "        if not mods[dep]['enabled']:\n"
            "            holds.append(f'disabled_module:{dep}')\n"
            "    for dep in wf.get('depends_on_helpers', []):\n"
            "        if not helpers[dep]['enabled']:\n"
            "            holds.append(f'disabled_helper:{dep}')\n"
            "    holds = sorted(set(holds))\n"
            "    if holds:\n"
            "        any_hold = True\n"
            "    wfs.append({'id': wf['id'], 'status': 'held' if holds else 'ready', 'holds': holds})\n"
            "blocked_wfs = sorted(w['id'] for w in wfs if w['status'] == 'held')\n"
            "decision_action = 'shadow_only' if (og_out is not None and not any_hold) else 'retain'\n"
            "out = {\n"
            "    'schema': 'monarr.installation_check.v1',\n"
            "    'evidence_intake_only': True,\n"
            "    'qualification_claim': False,\n"
            "    'safety_hold': any_hold,\n"
            "    'installation_holds': inst_holds,\n"
            "    'workflows': wfs,\n"
            "    'local_decision': {\n"
            "        'action': decision_action,\n"
            "        'live_switch_authorized': False,\n"
            "        'retirement_authorized': False,\n"
            "        'references_source': 'declared_inputs',\n"
            "        'boot_proof': False,\n"
            "        'live_actions_or_proposals': False,\n"
            "        'blocked_workflows': blocked_wfs,\n"
            "        'return_points': return_points_out,\n"
            "    },\n"
            "}\n"
            "if og_out is not None:\n"
            "    out['ownership_graph'] = og_out\n"
            "print(json.dumps(out))\n"
        )
        with tempfile.TemporaryDirectory(prefix="monarr-rehearsal-test-") as raw_dir:
            tmp = Path(raw_dir)
            xtask_stub = tmp / "xtask_stub.py"
            xtask_stub.write_text(stub_script, encoding="utf-8")
            os.chmod(xtask_stub, 0o700)
            binary_stub = tmp / "monarr_stub"
            binary_stub.write_bytes(b"synthetic-binary-bytes")
            os.chmod(binary_stub, 0o700)

            ok, summary = run_rehearsal(xtask_stub, binary_stub, repo_root)
            self.assertTrue(ok)
            self.assertFalse(summary["false_qualification_reported"])
            self.assertEqual(len(summary["scenarios"]), 14)
            by_name = {s["scenario"]: s for s in summary["scenarios"]}
            for scoped_name in (
                "ownership_graph_missing_return_point_held",
                "ownership_graph_stale_fingerprint_held",
                "ownership_graph_missing_fingerprint_held",
                "ownership_graph_missing_consumer_fingerprint_held",
            ):
                wfs = {w["id"]: w for w in by_name[scoped_name]["workflows"]}
                self.assertEqual(wfs["sonarr.monitor"]["status"], "held")
                self.assertEqual(wfs["sabnzbd.native"], {"id": "sabnzbd.native", "status": "ready", "holds": []})
            scoped_helper = {
                w["id"]: w
                for w in by_name["ownership_graph_disabled_upstream_helper_scoped"]["workflows"]
            }
            self.assertEqual(scoped_helper["sonarr.monitor"]["status"], "held")
            self.assertEqual(scoped_helper["sabnzbd.native"]["status"], "held")
            self.assertEqual(scoped_helper["lidarr.album"], {"id": "lidarr.album", "status": "ready", "holds": []})

            # Verify false qualification detection when qualification_claim is True.
            self.assertFalse(
                check_no_qualification_claim(
                    {"evidence_intake_only": True, "qualification_claim": True}
                )
            )

    def test_ownership_graph_leakage_and_authority_checks(self) -> None:
        og = build_synthetic_ownership_graph()
        self.assertTrue(og["strict"])
        self.assertEqual(len(og["owners"]), 3)
        self.assertEqual(len(og["consumers"]), 1)
        self.assertEqual(len(og["dependencies"]), 2)
        self.assertEqual(len(og["owners"][0]["fingerprint"]), 64)
        self.assertEqual(len(og["owners"][1]["fingerprint"]), 64)
        self.assertEqual(og["consumers"][0]["version"], "1.0.0")
        self.assertEqual(
            og["consumers"][0]["fingerprint"], og["owners"][0]["fingerprint"]
        )
        self.assertTrue(
            check_no_output_leakage(
                {
                    "evidence_intake_only": True,
                    "qualification_claim": False,
                    "ownership_graph": {"status": "ready", "holds": []},
                }
            )
        )
        for leaked in (
            {"account": "synthetic_svc_monarr"},
            {"account": "synthetic_svc_usenet"},
            {"authorize_cutover": True},
            {"retire_legacy": True},
        ):
            self.assertFalse(check_no_output_leakage(leaked))

    def test_local_decision_validation_and_leakage_regressions(self) -> None:
        base_retain = {
            "schema": "monarr.installation_check.v1",
            "evidence_intake_only": True,
            "qualification_claim": False,
            "safety_hold": False,
            "installation_holds": [],
            "workflows": [
                {"id": "sonarr.monitor", "status": "ready", "holds": []},
                {"id": "sabnzbd.native", "status": "ready", "holds": []},
            ],
            "local_decision": {
                "action": "retain",
                "live_switch_authorized": False,
                "retirement_authorized": False,
                "references_source": "declared_inputs",
                "boot_proof": False,
                "live_actions_or_proposals": False,
                "blocked_workflows": [],
                "return_points": [],
            },
        }
        self.assertTrue(validate_local_decision(base_retain))
        self.assertTrue(check_no_output_leakage(base_retain))
        self.assertIs(base_retain["local_decision"]["retirement_authorized"], False)

        shadow_ready = copy.deepcopy(base_retain)
        shadow_ready["ownership_graph"] = {"status": "ready", "holds": []}
        shadow_ready["local_decision"]["action"] = "shadow_only"
        shadow_ready["local_decision"]["return_points"] = [
            {
                "owner_id": "sonarr.monitor",
                "workflow_id": "sonarr.monitor",
                "reference": "sonarr.monitor.return",
            }
        ]
        self.assertTrue(validate_local_decision(shadow_ready))
        self.assertTrue(check_no_output_leakage(shadow_ready))

        # Missing or non-dict local_decision
        missing_ld = copy.deepcopy(base_retain)
        missing_ld.pop("local_decision")
        self.assertFalse(validate_local_decision(missing_ld))
        for bad_ld in (None, [], "retain", 0):
            bad_report = copy.deepcopy(base_retain)
            bad_report["local_decision"] = bad_ld
            self.assertFalse(validate_local_decision(bad_report))

        # Missing field or unexpected extra key
        for req_key in list(base_retain["local_decision"].keys()):
            missing_field = copy.deepcopy(base_retain)
            missing_field["local_decision"].pop(req_key)
            self.assertFalse(validate_local_decision(missing_field))
        extra_key = copy.deepcopy(base_retain)
        extra_key["local_decision"]["unexpected_extra"] = "nope"
        self.assertFalse(validate_local_decision(extra_key))

        extra_rp_key = copy.deepcopy(shadow_ready)
        extra_rp_key["local_decision"]["return_points"][0]["extra"] = "nope"
        self.assertFalse(validate_local_decision(extra_rp_key))

        # Strict 'is False' checks (reject None/null, 0, 1, True, "true", "false")
        for bool_key in (
            "retirement_authorized",
            "live_switch_authorized",
            "boot_proof",
            "live_actions_or_proposals",
        ):
            for bad_val in (None, 0, 1, True, "true", "false"):
                bad_bool = copy.deepcopy(base_retain)
                bad_bool["local_decision"][bool_key] = bad_val
                self.assertFalse(validate_local_decision(bad_bool))
                if bool_key == "retirement_authorized":
                    self.assertFalse(check_no_output_leakage(bad_bool))

        # Action & blocked_workflows & references_source checks
        wrong_shadow = copy.deepcopy(base_retain)
        wrong_shadow["local_decision"]["action"] = "shadow_only"
        self.assertFalse(validate_local_decision(wrong_shadow))

        held_graph = copy.deepcopy(shadow_ready)
        held_graph["safety_hold"] = True
        held_graph["workflows"][0]["status"] = "held"
        held_graph["workflows"][0]["holds"] = ["disabled_helper:par2"]
        held_graph["local_decision"]["action"] = "retain"
        held_graph["local_decision"]["blocked_workflows"] = ["sonarr.monitor"]
        self.assertTrue(validate_local_decision(held_graph))

        held_wrong_action = copy.deepcopy(held_graph)
        held_wrong_action["local_decision"]["action"] = "shadow_only"
        self.assertFalse(validate_local_decision(held_wrong_action))

        held_wrong_blocked = copy.deepcopy(held_graph)
        held_wrong_blocked["local_decision"]["blocked_workflows"] = []
        self.assertFalse(validate_local_decision(held_wrong_blocked))

        wrong_retain = copy.deepcopy(shadow_ready)
        wrong_retain["local_decision"]["action"] = "retain"
        self.assertFalse(validate_local_decision(wrong_retain))

        bad_refs = copy.deepcopy(base_retain)
        bad_refs["local_decision"]["references_source"] = "inferred"
        self.assertFalse(validate_local_decision(bad_refs))

        # Extra nested forbidden tokens must still fail check_no_output_leakage
        nested_cases = []
        c1 = copy.deepcopy(shadow_ready)
        c1["local_decision"]["return_points"][0]["reference"] = "retire_legacy_ref"
        nested_cases.append(c1)
        c2 = copy.deepcopy(shadow_ready)
        c2["local_decision"]["return_points"][0]["owner_id"] = "cutover.owner"
        nested_cases.append(c2)
        c3 = copy.deepcopy(base_retain)
        c3["local_decision"]["blocked_workflows"] = ["synthetic_svc_monarr"]
        nested_cases.append(c3)
        c4 = copy.deepcopy(base_retain)
        c4["local_decision"]["extra_authority"] = "retire"
        nested_cases.append(c4)
        c5 = copy.deepcopy(shadow_ready)
        c5["ownership_graph"]["nested"] = {"account": "synthetic_svc_usenet"}
        nested_cases.append(c5)
        c6 = copy.deepcopy(shadow_ready)
        c6["ownership_graph"]["nested"] = {"action": "authorize_cutover"}
        nested_cases.append(c6)
        for bad_nested in nested_cases:
            self.assertFalse(check_no_output_leakage(bad_nested))

    def test_main_preserves_synthetic_default_and_supports_optional_isolated_check(
        self,
    ) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-cli-opt-test-") as raw_dir:
            tmp = Path(raw_dir)
            xtask_stub = tmp / "xtask_stub.py"
            xtask_stub.write_text(
                "#!/usr/bin/env python3\nimport json\n"
                "print(json.dumps({'schema':'monarr.installation_check.v1',"
                "'evidence_intake_only':True,'qualification_claim':False,"
                "'safety_hold':False,'installation_holds':[],"
                "'workflows':[{'id':'sonarr.monitor','status':'ready','holds':[]},"
                "{'id':'sabnzbd.native','status':'ready','holds':[]}],"
                "'local_decision':{'action':'retain','live_switch_authorized':False,"
                "'retirement_authorized':False,'references_source':'declared_inputs',"
                "'boot_proof':False,'live_actions_or_proposals':False,"
                "'blocked_workflows':[],'return_points':[]}}))\n",
                encoding="utf-8",
            )
            os.chmod(xtask_stub, 0o700)
            binary_stub = tmp / "monarr_stub"
            binary_stub.write_bytes(b"synthetic-binary-bytes")
            os.chmod(binary_stub, 0o700)

            # Default invocation without --isolated-check preserves synthetic rehearsal
            # and never attempts to execute binary_stub as a service daemon.
            called: list[tuple[Path, Path, Path, float]] = []

            def fake_isolated(
                xtask_path: Path,
                binary_path: Path,
                root: Path,
                timeout_secs: float = 20.0,
            ) -> tuple[bool, dict[str, object]]:
                called.append((xtask_path, binary_path, root, timeout_secs))
                return True, {"schema": "monarr.installation_startup_check.v1", "passed": True}

            orig_fn = globals()["run_isolated_startup_check"]
            globals()["run_isolated_startup_check"] = fake_isolated
            try:
                with contextlib.redirect_stdout(io.StringIO()):
                    rc_default = main(
                        ["--xtask", str(xtask_stub), "--binary", str(binary_stub), "--repo-root", str(repo_root)]
                    )
                self.assertEqual(called, [])
                self.assertEqual(rc_default, 1)  # stub xtask does not refuse scenarios 4/5

                with contextlib.redirect_stdout(io.StringIO()):
                    rc_opt = main(
                        [
                            "--xtask",
                            str(xtask_stub),
                            "--binary",
                            str(binary_stub),
                            "--repo-root",
                            str(repo_root),
                            "--isolated-check",
                            "--startup-timeout",
                            "5.0",
                        ]
                    )
                self.assertEqual(len(called), 1)
                self.assertEqual(called[0][3], 5.0)
                self.assertEqual(rc_opt, 1)
            finally:
                globals()["run_isolated_startup_check"] = orig_fn


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Offline black-box rehearsal for `xtask check-installation`."
    )
    parser.add_argument(
        "--xtask",
        required=True,
        type=Path,
        help="Path to explicit local xtask executable.",
    )
    parser.add_argument(
        "--binary",
        required=True,
        type=Path,
        help="Path to explicit local monarr executable.",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Checkout root containing Cargo.lock and docs/arr-rebuild/evidence/workflows.csv.",
    )
    parser.add_argument(
        "--isolated-check",
        action="store_true",
        help="Also run isolated disposable service startup and PATH helper evidence comparison.",
    )
    parser.add_argument(
        "--startup-timeout",
        type=float,
        default=20.0,
        help="Startup readiness timeout in seconds when --isolated-check is enabled.",
    )
    args = parser.parse_args(argv)

    ok, summary = run_rehearsal(args.xtask, args.binary, args.repo_root)
    if args.isolated_check:
        startup_ok, startup_summary = run_isolated_startup_check(
            args.xtask,
            args.binary,
            args.repo_root,
            timeout_secs=args.startup_timeout,
        )
        summary["isolated_startup_check"] = startup_summary
        ok = ok and startup_ok
        summary["all_passed"] = ok
    print(json.dumps(summary, indent=2))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
