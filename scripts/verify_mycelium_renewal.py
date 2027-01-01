#!/usr/bin/env python3
"""Exercise the actual membership worker and HTTPS relay on isolated loopback."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
CARGO = Path.home() / "bin/cargo-turn"
ARGS = ["--offline", "--locked", "-p", "monarr-swarm"]


def build_suites(*targets):
    """Build the selected test executables together and use Cargo's exact output paths."""
    args = []
    for target in targets:
        args.extend(["--lib"] if target == "monarr_swarm" else ["--bin", target])
    artifacts = subprocess.run(
        [CARGO, "test", *ARGS, *args, "--no-run", "--message-format=json"],
        cwd=ROOT, stdout=subprocess.PIPE)
    suites = {}
    for line in artifacts.stdout.splitlines():
        item = json.loads(line)
        if item["reason"] == "compiler-message":
            print(item["message"]["rendered"])
        if item["reason"] != "compiler-artifact" or not item["executable"] or not item["profile"]["test"]:
            continue
        name = item["target"]["name"]
        if name in targets:
            assert name not in suites, f"ambiguous test executable for {name}"
            suites[name] = Path(item["executable"])
    artifacts.check_returncode()
    assert set(suites) == set(targets), "missing test executable"
    # Verify the ignored entry points before provisioning any identities.
    # This also separates cold executable loading from protocol deadlines.
    required = {
        "monarr_swarm": ("live::tests::lab::member_key", "live::tests::lab::member_renew",
                         "live::tests::lab::quorum_setup"),
        "myceliumd": ("local::calendar_lab::serve", "pair::tests::lab::prepare", "pair::tests::lab::transfer",
                      "rewards::tests::coordinator::lab::lab_issuer",
                      "rewards::tests::coordinator::lab::lab_settler",
                      "rewards::tests::coordinator::lab::lab_measured",
                      "rewards::tests::coordinator::lab::lab_wallet_restart",
                      "rewards::tests::coordinator::lab::lab_wallet_audit",
                      "auth::testing::handoff_lab::prepare",
                      "mail_lab::standalone::serve", "mail_lab::standalone::serve_wallet"),
    }
    for target, binary in suites.items():
        listing = subprocess.check_output([binary, "--list", "--ignored"], cwd=ROOT, timeout=180, text=True)
        for label in required[target]:
            assert f"{label}: test" in listing.splitlines(), f"missing rehearsal case {label}"
    return suites


def build(*, quorum=False, governance=False, storage=False, integrated=False):
    binaries = ["--bin", "mycelium-renewald"]
    if quorum:
        binaries.extend(["--bin", "myceliumd"])
    if storage:
        binaries.extend(["-p", "monarr-storage", "--bin", "monarr-storaged"])
    if integrated:
        assert quorum and governance and storage
        binaries.extend(["--no-default-features", "-p", "monarr-bt", "--bin", "monarrbt",
                         "-p", "monarr", "--bin", "monarr"])
    subprocess.run([CARGO, "build", *ARGS, *binaries], check=True, cwd=ROOT)
    suites = build_suites("monarr_swarm", "myceliumd") if governance else build_suites("monarr_swarm")
    suite = suites["monarr_swarm"]
    return suite, suite.parent.parent / "mycelium-renewald", suites.get("myceliumd")


def run(suite, relay, root):
    issuer, member = root / "relay", root / "member"
    for folder in (issuer, member):
        folder.mkdir(mode=0o700)

    def test(directory, case, **extra):
        return subprocess.Popen(
            [suite, "--ignored", "--exact", "live::tests::lab::" + case], cwd=directory,
            env=dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root),
                     MYCELIUM_SYNTHETIC_LAB="1", **extra))

    assert test(member, "member_key").wait(15) == 0
    assert test(issuer, "authority", LAB_PUBLIC=(member / "lab-member.pub").read_text(),
                LAB_ADDR="127.0.0.1").wait(15) == 0
    shutil.move(issuer / "bootstrap.json", member / "bootstrap.json")
    server = subprocess.Popen([relay, "--credentials", issuer / "issuer", "--listen", "127.0.0.1:0"],
                              cwd=issuer, stdout=subprocess.PIPE, text=True)
    client = None
    try:
        label, addr = server.stdout.readline().strip().split()
        assert label == "ready" and addr.startswith("127.0.0.1:")
        client = test(member, "member_renew", LAB_RELAY=addr)
        state = issuer / "issuer"
        until = time.monotonic() + 20
        while not json.loads((state / "nonces.json").read_text())["nonces"]:
            assert client.poll() is None and time.monotonic() < until, "initial delivery failed"
            time.sleep(.1)
        (state / "next.json").replace(state / "bundle.json")
        assert client.wait(80) == 0
        assert len(json.loads((state / "nonces.json").read_text())["nonces"]) == 2
        print((member / "membership-result.json").read_text())
    finally:
        for proc in (client, server):
            if proc and proc.poll() is None:
                proc.terminate()
                proc.wait(5)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    with tempfile.TemporaryDirectory() as work:
        suite, relay, _ = build()
        run(suite, relay, Path(work))

