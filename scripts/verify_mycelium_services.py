#!/usr/bin/env python3
"""Check all five local executables together on disposable accounts and loopback."""
import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

import verify_mycelium_handoff as handoff
import mycelium_prefix_check

PROGRAMS = ("myceliumd", "mycelium-renewald", "monarr-storaged", "monarrbt", "monarr")
REQUIRED_CASES = (
    "auth::testing::handoff_lab::prepare",
    "mail_lab::standalone::serve",
    "mail_lab::standalone::serve_wallet",
    "rewards::tests::coordinator::lab::lab_settler",
    "rewards::tests::coordinator::lab::lab_issuer",
    "rewards::tests::coordinator::lab::lab_measured",
    "rewards::tests::coordinator::lab::lab_wallet_restart",
    "rewards::tests::coordinator::lab::lab_wallet_audit",
)


def build_directory(root):
    for folder in (root, root / "deps"):
        meta = folder.lstat()
        if not stat.S_ISDIR(meta.st_mode) or meta.st_mode & 0o022:
            raise ValueError("Expected an unaliased build directory without group or public write access")
    return root.resolve(strict=True)


def artifacts(root, suite, membership_suite=None):
    """Use one explicit Cargo output tree. Never search deps for the newest suite."""
    root = build_directory(root)
    if (suite.parent.is_symlink() or suite.parent.resolve(strict=True) != root / "deps"
            or not re.fullmatch(r"myceliumd-[a-f0-9]{16}", suite.name)):
        raise ValueError("Expected the myceliumd test executable from this bin-dir/deps")
    files = {program: root / program for program in PROGRAMS}
    files["test_helper"] = root / "deps" / suite.name
    if membership_suite is not None:
        if (membership_suite.parent.is_symlink() or membership_suite.parent.resolve(strict=True) != root / "deps"
                or not re.fullmatch(r"monarr_swarm-[a-f0-9]{16}", membership_suite.name)):
            raise ValueError("Expected the matching monarr_swarm test executable from this bin-dir/deps")
        files["membership_helper"] = root / "deps" / membership_suite.name
    return executable_files(files)


def executable_files(files):
    """Validate the exact program paths before fingerprinting or starting a lab."""
    seen = set()
    for name, path in files.items():
        meta = path.lstat()
        identity = meta.st_dev, meta.st_ino
        # Cargo can hard-link programs into deps. Two distinct roles must
        # never be fulfilled by the same inode.
        if (not stat.S_ISREG(meta.st_mode) or not meta.st_size or meta.st_mode & 0o6022
                or not os.access(path, os.X_OK) or identity in seen):
            raise ValueError(f"Invalid or aliased local executable for {name}")
        seen.add(identity)
    return files


def fingerprint(files):
    result = {}
    for name, path in files.items():
        digest = hashlib.sha256()
        with path.open("rb") as program:
            for block in iter(lambda: program.read(1024 * 1024), b""):
                digest.update(block)
        result[name] = digest.hexdigest()
    return result


def verify(suite, *, record=None):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    evidence = artifacts(suite.parent.parent, suite)
    suite = evidence["test_helper"]
    original = fingerprint(evidence)
    # First launch can be slow on a busy build host. Keep it separate from
    # deadlines for live authorization, witness jobs and command responses.
    with tempfile.TemporaryDirectory(prefix="my-help-", dir="/tmp") as work:
        env = dict(PATH="/usr/bin:/bin", HOME=work, TMPDIR=work, TOKIO_WORKER_THREADS="2")
        listing = subprocess.check_output([suite, "--list", "--ignored"], cwd=work, env=env,
                                          stdin=subprocess.DEVNULL, text=True, timeout=180)
        if not all(f"{case}: test" in listing.splitlines() for case in REQUIRED_CASES):
            raise RuntimeError("The selected myceliumd suite lacks required rehearsal cases")
        for name in PROGRAMS:
            subprocess.run([evidence[name], "--help"], cwd=Path(work), env=env, stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, check=True, timeout=180)
    if fingerprint(artifacts(suite.parent.parent, suite)) != original:
        raise RuntimeError("Executables changed during startup")
    import verify_mycelium_rewards as rewards

    def wallet(*modes):
        # All reward command helpers share this executable, including the
        # worker threads that perform simultaneous witness checks.
        prior = rewards.DAEMON
        try:
            rewards.DAEMON = evidence["myceliumd"]
            return rewards.run_built(suite, rewards.options(list(modes)))
        finally:
            rewards.DAEMON = prior

    results = dict(synthetic=True, separate_hosts=False, executable_sha256=original)
    for name, run in [
        ("prefix", lambda: mycelium_prefix_check.check(suite)),
        ("direct", lambda: handoff.run_built(suite, service=True)),
        ("integrated", lambda: handoff.run_built(suite, via_monarr=True, renew=True)),
        ("same_lease", lambda: wallet("--pack")),
        ("rewards", lambda: wallet("--wallet-service")),
        ("received", lambda: wallet("--received", "--corrections")),
    ]:
        print(f"Running {name}", file=sys.stderr, flush=True)
        results[name] = run() if record is None else record(name, run)
        if fingerprint(artifacts(suite.parent.parent, suite)) != original:
            raise RuntimeError("Executables changed during the rehearsal")
    return results


def main():
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, help="Prebuilt local Cargo output directory with all five programs")
    parser.add_argument("--suite", type=Path, help="Matching myceliumd test executable under --bin-dir/deps")
    args = parser.parse_args()
    if (args.bin_dir is None) != (args.suite is None):
        parser.error("--bin-dir and --suite must be supplied together")
    os.umask(0o077)
    if args.bin_dir is None:
        suite = handoff.build(via_monarr=True)
    else:
        try:
            suite = artifacts(args.bin_dir, args.suite)["test_helper"]
        except (ValueError, OSError) as exc:
            parser.error(str(exc))
    # This CLI owns its process. Once the build is done, no child should
    # inherit the caller's profile, endpoints, credentials or build settings.
    with tempfile.TemporaryDirectory(prefix="my-env-", dir="/tmp") as work:
        os.environ.clear()
        os.environ.update(PATH="/usr/bin:/bin", HOME=work, TMPDIR=work, TOKIO_WORKER_THREADS="2")
        results = verify(suite)
    print(json.dumps(results, sort_keys=True))


if __name__ == "__main__":
    main()
