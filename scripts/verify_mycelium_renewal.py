#!/usr/bin/env python3
"""Exercise the actual membership worker and HTTPS relay on isolated loopback."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import select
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
                         "live::tests::lab::quorum_setup", "live::tests::lab::authority"),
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


def rotate_when_applied(state, member, client):
    """Keep the original bundle in place through the relay's final recheck."""
    ready = member / "renewal-v0.ready"
    until = time.monotonic() + 20
    while not ready.is_file() or ready.read_bytes() != b"1":
        assert client.poll() is None and time.monotonic() < until, "initial installation not observed"
        time.sleep(.1)
    assert client.poll() is None
    assert len(json.loads((state / "nonces.json").read_text())["nonces"]) == 1
    (state / "next.json").replace(state / "bundle.json")


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(4)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(4)
    if proc.stdout:
        proc.stdout.close()


def relay_address(stdout, timeout=30):
    """Wait for a complete readiness line. A partial write must not hang the lab."""
    deadline = time.monotonic() + timeout
    ready = b""
    while b"\n" not in ready:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([stdout], [], [], remaining)[0]:
            raise TimeoutError("Renewal relay startup timed out")
        chunk = os.read(stdout.fileno(), 64)
        if not chunk or len(ready) + len(chunk) > 64:
            raise RuntimeError("Missing renewal relay address")
        ready += chunk
    match = re.fullmatch(rb"ready (127\.0\.0\.1:([1-9][0-9]{0,4}))\n", ready)
    if not match or int(match[2]) > 65535:
        raise RuntimeError("Invalid renewal relay address")
    return match[1].decode("ascii")


def run(suite, relay, root):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    issuer, member = root / "relay", root / "member"
    for folder in (issuer, member):
        folder.mkdir(mode=0o700)

    def test(directory, case, **extra):
        proc = subprocess.Popen(
            [suite, "--ignored", "--exact", "live::tests::lab::" + case], cwd=directory,
            env=dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root),
                     MYCELIUM_SYNTHETIC_LAB="1", **extra))
        cleanup.callback(stop, proc)
        return proc

    with ExitStack() as cleanup:
        assert test(member, "member_key").wait(15) == 0
        assert test(issuer, "authority", LAB_PUBLIC=(member / "lab-member.pub").read_text(),
                    LAB_ADDR="127.0.0.1").wait(15) == 0
        shutil.move(issuer / "bootstrap.json", member / "bootstrap.json")
        server = subprocess.Popen([relay, "--credentials", issuer / "issuer", "--listen", "127.0.0.1:0"],
                                  cwd=issuer, stdout=subprocess.PIPE)
        cleanup.callback(stop, server)
        client = test(member, "member_renew", LAB_RELAY=relay_address(server.stdout))
        state = issuer / "issuer"
        rotate_when_applied(state, member, client)
        assert client.wait(80) == 0
        assert len(json.loads((state / "nonces.json").read_text())["nonces"]) == 2
        result = json.loads((member / "membership-result.json").read_text())
        assert result["synthetic"] and result["transport_ready"] and result["listener_preserved"]
        assert result["state_before"] == "EXPIRED" and result["state_after"] == "ACTIVE"
        assert result["renewed_before_expiry"] and result["epoch_revision"] == 1
        assert result["denied_wrong_token"] and not result["repeated_request"]
        return result


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    with tempfile.TemporaryDirectory() as work:
        suite, relay, _ = build()
        print(json.dumps(run(suite, relay, Path(work)), sort_keys=True))

