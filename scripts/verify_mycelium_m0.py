#!/usr/bin/env python3
"""Run the M0 synthetic gate. Only the bounded JSON summary belongs in CI artifacts."""
import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import tempfile
import time
import traceback

import mycelium_baseline as baseline
import verify_mycelium_renewal as renewal
import verify_mycelium_season_pack as packs
import verify_mycelium_services as services
import verify_mycelium_standalone as standalone
from mycelium_baseline import require
from verify_mycelium_standalone import REPO, run_case

MIGRATIONS = (
    "db::snapshot_tests::interrupted_snapshot_keeps_last_complete_backup",
    "tests::premigration_backup_snapshot_created_on_upgrade",
    "tests::migration_recovery::v5_interrupted_upgrade_retry_and_restore",
    "tests::migration_recovery::future_schemas_are_refused_without_downgrade",
    "tests::capmail_v8_removes_routes_and_preserves_peer_trust_and_replay_guards",
    "tests::swarm_db_schema_pragmas_and_privacy_columns",
    "tests::catalog_fts5_triggers_and_lru_eviction",
    "tests::sigkill_crash_recovery_keeps_integrity_exclusive_wal_and_zero_shm",
    "tests::broker_seed_schema_guards_legacy_upgrade_and_binding_identity",
)
SMOKE = ("migration", "storage_owner", "economy", "observers", "standalone", "season",
         "season_pack", "different_ninth")
COMBINED = ("prefix", "direct", "integrated", "same_lease", "rewards", "received")
EXTENDED = ("renewal", "storage_startup", "governance", *COMBINED)
SUITES = {"smoke": SMOKE, "extended": EXTENDED}


def revision():
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=REPO, timeout=30, text=True).strip()
    commit = git("rev-parse", "--verify", "HEAD")
    require(re.fullmatch("[a-f0-9]{40}(?:[a-f0-9]{24})?", commit), "Unknown source revision")
    # A dirty checkout can change while retaining the same HEAD and dirty bit.
    # Pin the driver set, including these two files in a new checkout.
    drivers = set(git("ls-files", "scripts/mycelium_*.py", "scripts/verify_mycelium_*.py").splitlines())
    drivers.update(("scripts/verify_mycelium_m0.py", "scripts/mycelium_baseline.py",
                    "scripts/audit_mycelium_pool.py", "scripts/verify_mycelium_ecosystem.sh"))
    hashes = services.fingerprint({name: REPO / name for name in drivers})
    digest = hashlib.sha256(json.dumps(hashes, sort_keys=True).encode()).hexdigest()
    dirty = bool(git("status", "--porcelain", "--untracked-files=normal"))
    return dict(commit=commit, drivers_sha256=digest, dirty=dirty)


def rust_result(output, expected):
    """Libtest exits successfully even when a filter matches zero tests."""
    passed = re.findall(r"^test ([\w:]+) \.\.\. ok$", output, re.M)
    totals = re.findall(r"^test result: ok\. (\d+) passed; 0 failed; 0 ignored;", output, re.M)
    require(passed and totals == [str(len(passed))] and len(set(passed)) == len(passed)
            and (not expected or sorted(passed) == sorted(expected)), "Missing or skipped Rust test")
    return len(passed)


def cargo_programs(result):
    """Only use executables reported by this invocation, even on a warm build."""
    programs = {}
    for line in result.stdout.splitlines():
        if line.startswith('{"reason":'):
            item = json.loads(line)
            if item["reason"] == "compiler-message":
                print(item["message"]["rendered"], file=sys.stderr)
            if item["reason"] == "compiler-artifact" and item["executable"]:
                role = "tests" if item["profile"]["test"] else item["target"]["name"]
                require(role not in programs, "Ambiguous executable")
                programs[role] = Path(item["executable"])
        elif re.fullmatch(r"test [\w:]+ \.\.\. FAILED", line):
            print(line, file=sys.stderr)
    result.check_returncode()
    return services.executable_files(programs)


def rust(package, target, expected=()):
    cmd = [renewal.CARGO, "test", "--offline", "--locked", "-p", package, *target,
           "--message-format=json", "--", "--format", "pretty", "--color", "never"]
    if expected:
        cmd.extend(["--exact", *expected])
    # Only the parent crash test may choose its child's disposable database directory.
    env = os.environ.copy()
    env.pop("MONARR_SWARM_SIGKILL_CHILD_DIR", None)
    result = subprocess.run(cmd, text=True, cwd=REPO, stdout=subprocess.PIPE, env=env)
    programs = cargo_programs(result)
    require("tests" in programs, "Missing test executable")
    return dict(passed=rust_result(result.stdout, expected), executable_sha256=services.fingerprint(programs))


def original_reads(result, jobs):
    counts = result["original_peer_reads"]
    require(set(counts) == set(jobs) and all(type(n) is int and n > 0 for n in counts.values()),
            "Missing incumbent reads")
    return {job: counts[job] for job in jobs}


def counters(data, *names):
    """Project only known nonnegative integer measurements into the public report."""
    require(all(type(data[k]) is int and data[k] >= 0 for k in names), "Invalid counters")
    return {k: data[k] for k in names}


def confirmed(data, **expected):
    # True compares equal to 1 in Python. Require the exact evidence type too.
    require(all(type(data[k]) is type(v) and data[k] == v for k, v in expected.items()),
            "Unexpected fixture result")
    return expected


def peer_summary(peer):
    summary = counters(peer, "seed_to_first_piece_ns", "continuous_reads")
    tracker = counters(peer["tracker"], "announces", "periodic", "wire_bytes")
    tracker.update(confirmed(peer["tracker"], stopped_acknowledged=True))
    require(summary["seed_to_first_piece_ns"] > 0 and summary["continuous_reads"] >= 4
            and tracker["periodic"] > 0 and tracker["announces"] == tracker["periodic"] + 2
            and tracker["wire_bytes"] >= baseline.BLOCK + 2 * baseline.ROUNDS * baseline.SIZE,
            "Incomplete reader timeline")
    summary["tracker"] = tracker
    for window in ("before", "during_service"):
        sample = counters(peer[window], "reads", "verified_bytes", "elapsed_ns", "median_ns",
                          "max_ns", "bytes_per_second")
        require(sample["reads"] == baseline.ROUNDS * baseline.PIECES
                and sample["verified_bytes"] == baseline.ROUNDS * baseline.SIZE
                and 0 < sample["median_ns"] <= sample["max_ns"] <= sample["elapsed_ns"]
                and sample["bytes_per_second"] > 0, "Missing measurement window")
        summary[window] = sample
    return summary


def observer_case(root):
    observed = run_case(root, baseline.exercise)
    jobs = len(baseline.JOBS)
    controls = confirmed(observed["controls"], transient_duplicates=1, interrupted_reader=True,
                         rejected_private_fields=jobs)
    workload = confirmed(observed["workload"], payload_bytes=baseline.SIZE, block_bytes=baseline.BLOCK,
                         full_reads_per_window=baseline.ROUNDS, concurrent_seeds=jobs, cache="warm",
                         new_payload_budget_bytes=0, spending_budget_mbp=0)
    inventory = confirmed(observed["inventory"], profiles=1, active_jobs=jobs, pending_jobs=0,
                          broker_objects=1, broker_bindings=jobs, broker_writers=0,
                          broker_allows_writes=False, embedded_swarm=False, external_clients_configured=0,
                          host_writer_exclusion_verified=False)
    layout = observed["inventory"]["layout"]
    inventory["layout"] = counters(layout, "devices", "private_directories", "private_sockets",
                                   "private_files", "block_bytes", "available_bytes")
    for flag in ("privileged", "payload_owner_can_write"):
        require(type(layout[flag]) is bool, "Invalid access observation")
        inventory["layout"][flag] = layout[flag]
    require(set(observed["peers"]) == set(baseline.JOBS), "Missing incumbent")
    peers = {job: peer_summary(observed["peers"][job]) for job in baseline.JOBS}
    return dict(confirmed(observed, physical_files=1), peers=peers, inventory=inventory,
                controls=controls, workload=workload)


def standalone_case(root, scenario, files, names):
    result = run_case(root, scenario)
    require(result["physical_files"] == files and result["names"] == names, "Incomplete inventory")
    return dict(physical_files=files, names=names, original_peer_reads=original_reads(result, "AB"))


def pack_case(root, different):
    def run(lab):
        with ExitStack() as stack:
            return packs.exercise(lab, stack, different_ninth=different)
    result = run_case(root, run)
    if different:
        require(result["preview_only"] is True and result["registered"] is False
                and result["received_bytes"] == result["pack_announces"] == 0
                and result["physical_files"] == 2, "Unexpected conflicting edition")
    else:
        require(result["reused"] == [4, 9] and result["received_bytes"] == 8 * result["episode_bytes"] > 0
                and result["retry_bytes"] == 0 and result["physical_files"] == 10,
                "Unexpected season acquisition")
    return dict(received_bytes=result["received_bytes"], physical_files=result["physical_files"],
                original_peer_reads=original_reads(result, "ab"))


def smoke(root, record):
    record("observers", lambda: observer_case(root))
    record("standalone", lambda: standalone_case(root, standalone.verify, 3, 4))
    record("season", lambda: standalone_case(root, standalone.season, 10, 11))
    record("season_pack", lambda: pack_case(root, False))
    record("different_ninth", lambda: pack_case(root, True))


def combined_summary(name, result):
    """Keep only integer counters and explicit outcomes from the larger private reports."""
    if name == "prefix":
        summary = counters(result, "original_bytes", "proposed_bytes", "held_at_bytes", "preview_download_bytes")
        require(result["unchanged_partial"] is True and result["preview_download_bytes"] == 0
                and 0 < result["held_at_bytes"] < result["original_bytes"] < result["proposed_bytes"],
                "Incomplete prefix observation")
        return summary
    if name in ("direct", "integrated"):
        summary = counters(result, "film_bytes", "season_bytes", "resumed_bytes")
        require(result["upstream_offline"] is True and result["original_route_preserved"] is True
                and result["writers_after_recovery"] == 0 and result["film_bytes"] > 0
                and 0 < result["resumed_bytes"] < result["season_bytes"], "Incomplete handoff observation")
        summary.update(confirmed(result, film_replay_bytes=0, season_replay_bytes=0, physical_files_per_pool=4))
        return summary
    require(name in ("same_lease", "rewards", "received") and result["original_inode_preserved"] is True,
            "Incomplete wallet observation")
    return confirmed(result, distinct_witnesses=2, samples_per_check=8, observer_payload_files=0, replay_added_mbp=0)


def extended(root, files, record):
    import verify_mycelium_storage_startup as startup
    import verify_mycelium_quorum as quorum

    def renew():
        with tempfile.TemporaryDirectory(prefix="my-renew-", dir="/tmp") as work:
            result = renewal.run(files["membership_helper"], files["mycelium-renewald"], Path(work).resolve())
        return confirmed(result, epoch_revision=1, listener_preserved=True, renewed_before_expiry=True)

    def storage():
        def run(lab):
            with ExitStack() as stack:
                return startup.run(lab, 70, stack)
        result = run_case(root, run)
        summary = confirmed(result, physical_files=1, writers=0, pool_changes=0, premature_announces=0)
        for key in ("outage_seconds", "waiting_seconds"):
            seconds = result[key]
            require(type(seconds) in (float, int) and math.isfinite(seconds) and seconds >= 70,
                    "Incomplete storage outage")
            summary[key] = seconds
        return summary

    def governance():
        suite, relay, pair, confirm = quorum.prebuilt(root, files["test_helper"], files["membership_helper"])
        with tempfile.TemporaryDirectory(prefix="my-quorum-", dir="/tmp") as work:
            result = quorum.run(suite, relay, Path(work).resolve(), pair)
        require(confirm() and result["synthetic"] is True, "Missing roster rotation")
        return confirmed(result, members=2, roster=[5, 4])

    # Do not let a same-day test silently become an unqualified midnight test.
    require(86400 - time.time() % 86400 > 3600, "Start the extended suite away from UTC midnight")
    record("renewal", renew)
    record("storage_startup", storage)
    record("governance", governance)
    services.verify(files["test_helper"], record=record)


def prepare(suite):
    if suite == "extended":
        membership, _, pair = renewal.build(quorum=True, governance=True, storage=True, integrated=True)
        return pair.parent.parent, services.artifacts(pair.parent.parent, pair, membership)
    build = subprocess.run([REPO / "scripts/verify_mycelium_ecosystem.sh", "--build-only"],
                           cwd=REPO, text=True, stdout=subprocess.PIPE)
    files = cargo_programs(build)
    require(set(files) == set(services.PROGRAMS) - {"mycelium-renewald"}, "Missing service executable")
    root = services.build_directory(files["myceliumd"].parent)
    require(all(path.name == name and path.parent.resolve() == root for name, path in files.items()),
            "Mixed service build directories")
    return root, files


def verify(suite):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    cases = {name: {"status": "skipped"} for name in SUITES[suite]}
    report = dict(format=1, suite=suite, synthetic=True, production_qualified=False, ok=False,
                  platform=dict(system=platform.system(), release=platform.release(), arch=platform.machine(),
                                logical_cpus=os.cpu_count()), started_utc=int(time.time()), cases=cases)
    stage = "build"
    files = None

    def record(name, run):
        nonlocal stage
        stage = name
        require(cases[name]["status"] == "skipped", "Repeated scenario")
        print(f"M0 {name}", file=sys.stderr, flush=True)
        start = time.monotonic_ns()
        result = run()
        require(isinstance(result, dict) and result, "Empty scenario")
        if files is not None and services.fingerprint(services.executable_files(files)) != report["executable_sha256"]:
            report["failure_reason"] = "executables_changed"
            raise baseline.MissingObservation("Executables changed")
        summary = combined_summary(name, result) if name in COMBINED else result
        cases[name] = dict(status="passed", elapsed_ns=time.monotonic_ns() - start, observed=summary)
        stage = "preflight"
        return result

    try:
        report["source"] = revision()
        if suite == "smoke":
            # Cargo's storage integration test can relink monarr-storaged with
            # different features. Build and pin the four services afterwards.
            record("migration", lambda: rust("monarr-swarm", ["--lib"], MIGRATIONS))
            record("storage_owner", lambda: rust("monarr-storage", ["--test", "storage_owner"]))
            record("economy", lambda: rust("monarr-swarm-econ", ["--lib"]))
        stage = "build"
        root, files = prepare(suite)
        report["executable_sha256"] = services.fingerprint(files)
        stage = "preflight"
        # No inherited operators, proxy settings, build settings or credentials in the lab.
        with tempfile.TemporaryDirectory(prefix="m0-env-", dir="/tmp") as home:
            saved_env = os.environ.copy()
            try:
                os.environ.clear()
                os.environ.update(PATH=os.defpath, HOME=home, TMPDIR=home, TOKIO_WORKER_THREADS="2")
                if suite == "extended":
                    extended(root, files, record)
                else:
                    smoke(root, record)
            finally:
                os.environ.clear()
                os.environ.update(saved_env)
        stage = "completion"
        require(all(case["status"] == "passed" for case in cases.values()), "Skipped scenario")
        require(report["source"] == revision(), "Source revision changed")
        report["ok"] = True
    except Exception as exc:
        # Never serialize a service reply, path, tracker request or exception message.
        if stage in cases:
            cases[stage] = {"status": "failed"}
        frames = traceback.extract_tb(exc.__traceback__)
        location = frames[-2] if frames[-1].name == "require" else frames[-1]
        reason = report.get("failure_reason", type(exc).__name__)
        print(f"M0 failed at {stage} ({reason}, {Path(location.filename).name} "
              f"line {location.lineno})", file=sys.stderr)
        report["failed_stage"] = stage
    return report


def write_report(path, report):
    # Create a new private file. Never mix subprocess stdout or stale results
    # into the one artifact eligible for upload.
    data = json.dumps(report, sort_keys=True, allow_nan=False)
    if path is None:
        print(data)
    else:
        with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as out:
            print(data, file=out)


@contextmanager
def diagnostics():
    # Redirect the actual descriptor too. The quorum helper starts Rust
    # children that inherit stdout without going through Python's print().
    sys.stdout.flush()
    saved = os.dup(1)
    try:
        os.dup2(2, 1)
        yield
    finally:
        sys.stdout.flush()
        os.dup2(saved, 1)
        os.close(saved)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", choices=SUITES, default="smoke")
    parser.add_argument("--report", type=Path, help="Create this new private JSON file instead of printing it")
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run without -O so assertions are enabled")
    if args.report and os.path.lexists(args.report):
        parser.error("Choose a new report path for each run")
    os.umask(0o077)
    # Keep ordinary cargo-turn tests from relinking the services during long rehearsals.
    target = Path(os.environ.get("CARGO_TARGET_DIR") or REPO / "target/mycelium-m0").absolute()
    os.environ["CARGO_TARGET_DIR"] = str(target)
    with diagnostics():
        result = verify(args.suite)
    write_report(args.report, result)
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
