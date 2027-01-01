#!/usr/bin/env python3
"""Exercise offline allocation, private wallet RPCs and signed delivery in two temporary profiles."""
import argparse
import base64
from contextlib import contextmanager, ExitStack, nullcontext
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier
from datetime import datetime, timezone
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import stat
import sqlite3
import subprocess
import sys
import tempfile
import time
from uuid import uuid4

from mycelium_delivery_checks import verify_delivery
from mycelium_review_checks import verify_review
from mycelium_service_pool import service_pool
from verify_mycelium_standalone import BLOCK, changes
from verify_mycelium_renewal import CARGO, ROOT, build_suites
DAEMON = Path(os.getenv("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "debug/myceliumd"
COMMON = ["--offline", "--locked", "-p", "monarr-swarm", "--bin", "myceliumd"]


def start(suite, work, role, **env):
    cmd = [suite, "--ignored", "--exact", f"rewards::tests::coordinator::lab::lab_{role}"]
    # Keep test runner progress out of the combined JSON report.
    return subprocess.Popen(cmd, cwd=work, stdin=subprocess.DEVNULL, stdout=sys.stderr,
                            env=dict(PATH="/usr/bin:/bin", HOME=str(work.parent),
                            TMPDIR=str(work.parent), MYCELIUM_SYNTHETIC_LAB="1", **env))


def exchange(src, dst):
    data = src.read_bytes()
    assert 0 < len(data) <= 96 * 1024
    with dst.open("xb") as f:
        f.write(data)
    return json.loads(data)


def cli(*args):
    if "--authority" in args:
        return authority_cli(*args)
    reply = json.loads(subprocess.check_output([DAEMON, *args], timeout=15))
    assert reply["ok"]
    return reply


def authority_cli(*args, denied=False):
    """The offline operator sees only its synthetic files and explicit flags."""
    role = "--reviewer" if args[0] == "review-correction" else "--authority"
    root = args[args.index(role) + 1].parent
    run = subprocess.run([DAEMON, *args], cwd=root, stdin=subprocess.DEVNULL, capture_output=True,
                         env=dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root)), timeout=15)
    if denied:
        assert run.returncode == 1 and not run.stdout
        if args[0] == "service-statement":
            assert run.stderr.startswith(b"myceliumd: service statement held.")
            assert len(run.stderr) < 160 and b"/" not in run.stderr
        elif args[0] == "issue-progress":
            assert run.stderr.startswith(b"myceliumd: service progress held.")
            assert len(run.stderr) < 160 and b"/" not in run.stderr
        elif args[0] == "verify-wallet":
            assert run.stderr.startswith(b"myceliumd: wallet audit held.")
            assert len(run.stderr) < 160 and b"/" not in run.stderr
        elif args[0] == "allocate-reward":
            assert run.stderr.startswith(b"myceliumd: reward allocation held")
            assert len(run.stderr) < 256 and b"/" not in run.stderr and b"127.0.0.1" not in run.stderr
        elif args[0] in ("review-correction", "order-correction", "reconcile-correction"):
            assert run.stderr.startswith(b"myceliumd: reward correction held.")
            assert len(run.stderr) < 160 and b"/" not in run.stderr
        else:
            assert run.stderr == (b"myceliumd: rescue funding held. Check the private authority journal, "
                                  b"signed terms and budget\n")
        return
    assert run.returncode == 0 and not run.stderr, "offline authority failed or printed diagnostics"
    result = json.loads(run.stdout)
    assert result["ok"] is True
    return result


def check_service_history(authority, key, seconds, *, batch, posted):
    """Use a signed claim as the selector. Never count the request as service."""
    def read(root, claim=key, *, denied=False):
        return authority_cli("service-statement", "--authority", root, "--id", claim, denied=denied)

    db = authority / "allocations.sqlite"
    before = private_read(db)
    report = read(authority)
    expected = dict(confirmed_intervals=int(batch and posted), pending_intervals=int(batch and not posted),
                    unscoped_intervals=int(not batch), verified_seconds=seconds if batch and posted else 0,
                    qualifying_months=0, first_watch_at=None, long_service_at=None)
    assert report == dict(ok=True, service=expected)
    assert private_read(db) == before
    if not posted:
        existing = set(authority.glob("progress-*.json"))
        for flags in ([], ["--execute"]):
            authority_cli("issue-progress", "--authority", authority, "--id", key, *flags, denied=True)
        assert private_read(db) == before and existing == set(authority.glob("progress-*.json"))
    if posted:
        assert read(authority) == report
        read(authority, uuid4().hex, denied=True)
        # Only synthetic ledger metadata in this scratch directory. The source
        # journal and the running seeders are never modified for fault tests.
        with tempfile.TemporaryDirectory(dir=authority.parent) as tmp:
            root = Path(tmp)
            publish(root / "reward-trust.json", private_read(authority / "reward-trust.json"))
            scratch = root / "allocations.sqlite"
            scratch.touch(mode=0o600)
            source = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)
            dest = sqlite3.connect(scratch)
            try:
                source.backup(dest)
                assert read(root) == report
                for statement in (
                    "UPDATE rescue_delivery_v1 SET report='{}'",
                    "UPDATE swarm_rescue_issued_v1 SET finish=finish+1",
                    "UPDATE swarm_ledger_tx SET claim='{}'",
                    "DELETE FROM rescue_funding_v1",
                ):
                    source.backup(dest)
                    with dest:
                        assert dest.execute(statement).rowcount > 0
                    read(root, denied=True)
            finally:
                dest.close()
                source.close()
        assert private_read(db) == before
    return expected


def private_read(path):
    # Never follow an exchange symlink or accept an alias into another role.
    assert path.resolve(strict=True) == path
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as file:
        meta = os.fstat(file.fileno())
        assert stat.S_ISREG(meta.st_mode) and meta.st_uid == os.getuid()
        assert meta.st_nlink == 1 and meta.st_mode & 0o077 == 0
        assert 0 < meta.st_size <= 1024 * 1024
        data = file.read(meta.st_size + 1)
        assert len(data) == meta.st_size
        return data


def publish(path, data):
    pending = path.with_suffix(".pending")
    with pending.open("xb") as file:
        os.fchmod(file.fileno(), 0o600)
        file.write(data)
        file.flush()
        os.fsync(file.fileno())
    assert not path.exists()
    pending.rename(path)


def witness_cli(state, action, *args, denied=False, competing=False):
    # A witness receives only its own state. In particular it never inherits
    # the wallet, payload paths, broker socket or even the exchange path.
    env = dict(PATH="/usr/bin:/bin", HOME=str(state.parent), TMPDIR=str(state.parent))
    run = subprocess.run([DAEMON, action, "--state", state, *args], env=env, cwd=state.parent,
                         stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    if denied or (competing and run.returncode == 1):
        assert run.returncode == 1 and not run.stdout
        assert run.stderr == (b"myceliumd: witness held. Check private state, assignment, "
                              b"current standing and any unfinished claim\n")
        return
    assert run.returncode == 0 and not run.stderr, "witness operation failed or printed diagnostics"
    result = json.loads(run.stdout)
    assert result["ok"] is True and result["preview"] == ("--execute" not in args)
    return result


@contextmanager
def independent_witnesses():
    with ExitStack() as stack:
        def private_root():
            return Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="mywi-", dir="/tmp"))).resolve()

        channel = private_root()
        witnesses = []
        keys = set()
        for i in range(2):
            state = private_root() / "state"
            state.mkdir(mode=0o700)
            init = witness_cli(state, "init-witness", "--execute")
            data = private_read(state / "public.json")
            public = json.loads(data)
            assert set(public) == {"observer_key", "witness_key"}
            assert init == dict(ok=True, preview=False, initialized=True, **public)
            for key in public.values():
                decoded = base64.urlsafe_b64decode(key + "=")
                assert len(decoded) == 32 and base64.urlsafe_b64encode(decoded).rstrip(b"=") == key.encode()
                keys.add(key)
            for name in ("observer.pk8", "witness.pk8"):
                path = state / name
                assert path.is_file() and not path.is_symlink() and path.stat().st_nlink == 1
                assert path.stat().st_mode & 0o077 == 0
            publish(channel / f"public-{i}.json", data)
            witnesses.append((state, public))
        assert len(keys) == 4
        yield channel, witnesses


def canonical(document):
    return json.dumps(document, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


@contextmanager
def changed_input(path, replacement, *, park=None):
    """Damage one synthetic input. A refusal must leave it exactly as found."""
    if park is None:
        data = private_read(path)
        assert replacement != data
        path.unlink()
    else:
        # Move the fixture aside without opening private keys or duplicating
        # them. Keep the exact original inode for subsequent delivery checks.
        meta = path.lstat()
        assert stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1 and meta.st_uid == os.getuid()
        assert meta.st_mode & 0o077 == 0 and not (park / path.name).exists()
        path.rename(park / path.name)
    if replacement is not None:
        publish(path, replacement)
    try:
        yield
    finally:
        if replacement is None:
            assert not path.exists()
        else:
            assert private_read(path) == replacement
            path.unlink()
        if park is None:
            publish(path, data)
        else:
            (park / path.name).rename(path)


def verify_witness_inputs(command, assignment, products):
    state = command[0]
    trust = state / "trust.json"
    epoch = state / "epoch.key"
    pins = json.loads(private_read(trust))
    job = json.loads(private_read(assignment))
    assert pins["endpoint"] == job["payload"]["endpoint"]
    assert job["payload"]["policy"]["terms"]["require_coverage"]
    budget = job["payload"]["approval"]["payload"]["coverage_v1"]["budget_id"]
    host, port = pins["endpoint"].rsplit(":", 1)
    assert host == "127.0.0.1" and 1024 <= int(port) <= 65535
    job["payload"]["endpoint"] = "127.0.0.1:1"
    epoch_bytes = private_read(epoch)
    assert len(epoch_bytes) == 32
    expired = int(time.time()) - 1
    for path, replacement in (
        (assignment, canonical(job)),
        (trust, canonical(dict(pins, endpoint="127.0.0.1:1"))),
        (trust, canonical(dict(pins, revoked=[pins["target_id"]]))),
        (trust, canonical(dict(pins, revoked=[budget]))),
        (trust, canonical(dict(pins, revoked=[job["payload"]["approval"]["payload"]["edition_id"]]))),
        (trust, canonical(dict(pins, governance_generation=pins["governance_generation"] + 1))),
        (trust, canonical(dict(pins, checked_at=expired - 60, expires_at=expired))),
        (epoch, bytes([epoch_bytes[0] ^ 1]) + epoch_bytes[1:]),
    ):
        with changed_input(path, replacement):
            witness_cli(*command, "--execute", denied=True)
        assert not any(path.exists() for path in products)
    preview = witness_cli(*command)
    assert preview == dict(ok=True, preview=True, observed=False, replayed=False)
    assert not any(path.exists() for path in products)


@contextmanager
def answer(channel, i, job, assignment):
    """Exercise the installed control client against a test-enrolled recipient."""
    root = channel / "responses"
    bundle = root / job
    claim = root / f"answered-{job}.sha256"
    marker = root / f"bound-{job}.json"

    def claims():
        return {p: (p.stat().st_ino, p.stat().st_mtime_ns, private_read(p))
                for p in root.glob("answered-*.sha256")}

    previous = claims()
    # The second job follows the extra, deliberately interrupted response.
    assert len(previous) == (0 if i == 0 else 2)
    consent = bundle / "consent.json"
    pins = json.loads(private_read(consent))
    target = json.loads(private_read(assignment))["payload"]
    digest = hashlib.sha256(canonical(json.loads(private_read(assignment)))).hexdigest()
    assert pins["job_sha256"] == digest
    args = [DAEMON, "--socket", channel / f"seeder-{i}.socket", "answer-rescue", "--id", job]

    def deny(expected=None, command=None, *, preview=False):
        invocation = list(command or args)
        if not preview:
            invocation.append("--execute")
        run = subprocess.run(invocation, timeout=6, capture_output=True)
        assert run.returncode == 1 and not run.stderr
        reply = json.loads(run.stdout)
        assert set(reply) == {"ok", "error"} and reply["ok"] is False
        if expected is None:
            assert reply["error"] in ("rescue_held", "rescue_authority_held", "responder_staging_held")
        else:
            assert reply["error"] == expected, reply

    control = args[1:3]
    install = [*control, "import-rescue-manifest", "--id", job]

    def records():
        status = cli(*control, "status")
        assert status["catalog_sync_cursor"] == 0 and status["rescue_responder_configured"]
        return cli(*control, "catalog", "--query", "synthetic")["releases"]

    manifest = bundle / "manifest.json"
    original = private_read(manifest)
    assert hashlib.sha256(original).hexdigest() == target["manifest_sha256"]
    assert len(records()) == i
    # These are real, active broker owners. Substituting another episode's
    # owner and updating local consent must still leave this job unclaimed.
    approvals = bundle / "approvals.json"
    original_approval = private_read(approvals)
    files = json.loads(original_approval)[0]["files"]
    bindings = cli(*control, "bindings")["bindings"]
    active = {"mycelium:" + b["id"]: b for b in bindings}
    assert len(bindings) == len(active) == len(files) == 3
    assert {file["owner"] for file in files} == active.keys()
    for idx, file in enumerate(files):
        signed = active[file["owner"]]
        assert signed["verified"] and signed["bindings"] == 3 and signed["signature"]
        assert signed["public_key"] == target["target"]["profile_id"]
        assert all(signed[k] == file[k] for k in ("object_id", "sha256"))
        swapped = json.loads(original_approval)
        swapped[0]["files"][idx]["owner"] = files[(idx + 1) % len(files)]["owner"]
        forged = canonical(swapped)
        repinned = dict(pins, approvals_sha256=hashlib.sha256(forged).hexdigest())
        with changed_input(approvals, forged), changed_input(consent, canonical(repinned)):
            deny("rescue_binding_held")
            if idx == 0:
                deny("rescue_binding_held", preview=True)
                deny("rescue_binding_held", [DAEMON, *install], preview=True)
                deny("rescue_binding_held", [DAEMON, *install])
        assert len(records()) == i and claims() == previous and not marker.exists()
    if i == 0:
        deny("rescue_manifest_required")
    changed = json.loads(original)
    changed["envelope"]["payload"]["title"] += " altered"
    with changed_input(manifest, canonical(changed)):
        deny("rescue_manifest_held", [DAEMON, *install])
    assert cli(*install) == dict(ok=True, preview=True, present=bool(i), inserted=False)
    assert len(records()) == i
    assert cli(*install, "--execute") == dict(ok=True, preview=False, present=True, inserted=not i)
    assert cli(*install, "--execute") == dict(ok=True, preview=False, present=True, inserted=False)
    assert len(records()) == 1 and records()[0]["title"] == "Synthetic Service"
    assert not claim.exists() and not marker.exists()

    epoch = bundle / "epoch.key"
    key = private_read(epoch)
    for path, replacement in (
        (consent, None),
        (consent, canonical(dict(pins, listen="0.0.0.0:0"))),
        (consent, canonical(dict(pins, job_sha256="00" * 32))),
        (consent, canonical(dict(pins, revoked=[target["observer_id"]]))),
        (consent, canonical(dict(pins, revocation_delta_seq=pins["revocation_delta_seq"] + 1))),
        (bundle / "approvals.json", b"[]"),
        (epoch, bytes([key[0] ^ 1]) + key[1:]),
    ):
        with changed_input(path, replacement):
            deny()
        assert not claim.exists() and not marker.exists()
    preview = cli(*args[1:])
    assert preview == dict(ok=True, preview=True, answered=False)
    assert not claim.exists() and not marker.exists()
    with subprocess.Popen([*args, "--execute"], stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        try:
            stop = time.monotonic() + 45
            while not marker.exists() or marker.stat().st_size == 0:
                if child.poll() is not None or time.monotonic() >= stop:
                    raise RuntimeError("seeder did not bind")
                time.sleep(.03)
            assert private_read(claim) == digest.encode()
            address = json.loads(private_read(marker))
            assert address["job_sha256"] == digest and address["listen"].startswith("127.0.0.1:")
            committed = claims()
            assert committed.keys() == previous.keys() | {claim}
            assert all(committed[p] == v for p, v in previous.items())
            # Hold both observers before their handshake until the bound
            # responder has revalidated the same credential via CAPMail.
            refreshed = channel / f"refreshed-{i}.sha256"
            assert not refreshed.exists()
            publish(channel / f"refresh-{i}.sha256", digest.encode())
            while not refreshed.exists() or refreshed.stat().st_size < 64:
                if child.poll() is not None or time.monotonic() >= stop:
                    raise RuntimeError("bound responder did not survive CAPMail refresh")
                time.sleep(.03)
            assert private_read(refreshed) == digest.encode()
            assert claims() == committed and json.loads(private_read(marker)) == address
            deny("rescue_busy")
            started = time.monotonic()
            yield address["job_sha256"].encode("ascii")
            stdout, stderr = child.communicate(timeout=10)
            if child.returncode != 0 or stderr:
                # Do not log raw output, private paths or identifiers.
                reason = "unexpected reply"
                if child.returncode == 1 and not stderr:
                    try:
                        code = json.loads(stdout).get("error")
                        if code in ("rescue_held", "rescue_authority_held", "responder_staging_held"):
                            reason = code
                    except (ValueError, AttributeError):
                        pass
                elapsed = round(1000 * (time.monotonic() - started))
                raise AssertionError(f"boundary {i + 1} responder failed after {elapsed} ms ({reason})")
            assert json.loads(stdout) == dict(ok=True, preview=False, answered=True)
        finally:
            if child.poll() is None:
                child.kill()
    deny("rescue_consumed")
    assert claims() == committed
    assert private_read(claim) == digest.encode()
    assert not list(root.glob(".responder-*"))



def observe(channel, i, state, public):
    job = str(i + 1) * 32
    source = channel / f"job-{i}"
    assignment = state / f"job-{job}.json"
    for name in ("trust.json", "standing.scap", "epoch.key", "metainfo.torrent", assignment.name):
        data = private_read(source / name)
        # Equivalent job formatting must survive claim, report delivery and review.
        if i == 0 and name == assignment.name:
            data = data.rstrip() + b"\n"
        publish(state / name, data)
    command = [state, "observe-rescue", "--id", job]
    output = state / f"check-{job}.json"
    claim = state / f"claim-{job}.sha256"
    receipt = state / f"receipt-{job}.json"
    snapshot = state / f"snapshot-{job}.json"
    products = (output, claim, receipt, snapshot)
    verify_witness_inputs(command, assignment, products)
    ready = state / f"ready-{job}.sha256"
    digest = hashlib.sha256(canonical(json.loads(private_read(assignment)))).hexdigest().encode()
    wrong = (b"0" if digest[0] != ord("0") else b"1") + digest[1:]
    # Neither a timeout nor a marker for another signed job can consume this job.
    for marker in (None, wrong):
        if marker is not None:
            publish(ready, marker)
        started = time.monotonic()
        witness_cli(*command, "--execute", "--wait-ready-seconds", "1", denied=True)
        if marker is None:
            assert time.monotonic() - started >= .95, "witness skipped the readiness wait"
        assert not any(path.exists() for path in products)
        if marker is not None:
            assert private_read(ready) == marker
            ready.unlink()
        assert not ready.exists()
    # Both callers start from the same preview. The losing process can see
    # a pending claim or the finished receipt, never a second new result.
    barrier = Barrier(3)

    def compete():
        barrier.wait(timeout=5)
        return witness_cli(*command, "--execute", "--wait-ready-seconds", "10", competing=True)

    with ThreadPoolExecutor(max_workers=2) as pool:
        attempts = [pool.submit(compete) for _ in range(2)]
        barrier.wait(timeout=5)
        with answer(channel, i, job, assignment) as readiness:
            assert not any(attempt.done() for attempt in attempts)
            assert not any(path.exists() for path in products)
            assert readiness == digest
            publish(ready, readiness)
            results = [attempt.result() for attempt in attempts]
    results.remove(dict(ok=True, preview=False, observed=True, replayed=False))
    assert results[0] in (None, dict(ok=True, preview=False, observed=True, replayed=True))
    original = private_read(output)
    commitment = private_read(claim)
    assert commitment == private_read(ready) == digest
    assert commitment == hashlib.sha256(canonical(json.loads(private_read(assignment)))).hexdigest().encode()
    sealed = private_read(receipt)
    envelope = json.loads(sealed)
    assert envelope["signer_pubkey_b64"] == public["witness_key"]
    assert envelope["payload"] == {"job_sha256": commitment.decode(),
                                   "check_sha256": hashlib.sha256(original).hexdigest()}
    # Pin only the public authorization facts for this observation. The
    # historical delivery proof must have no standing token or epoch secret.
    archived = private_read(snapshot)
    stamp = snapshot.stat()
    assert stat.S_IMODE(stamp.st_mode) == 0o600
    record = json.loads(archived)
    assert set(record) == {"trust", "seal"}
    pins = json.loads(private_read(state / "trust.json"))
    assert pins.pop("epoch_sha256") == hashlib.sha256(private_read(state / "epoch.key")).hexdigest()
    pins["membership"] = {name: pins["membership"][name] for name in ("genesis", "certificate")}
    assert record["trust"] == pins
    seal = record["seal"]
    assert set(seal) == set(envelope) and seal["signer_pubkey_b64"] == public["witness_key"]
    assert seal["swarm_id_hex"] == pins["swarm_id"]
    assert seal["payload"] == dict(envelope["payload"], trust_sha256=hashlib.sha256(canonical(pins)).hexdigest())

    def unchanged_snapshot():
        info = snapshot.stat()
        assert (info.st_ino, info.st_mtime_ns, info.st_mode) == (stamp.st_ino, stamp.st_mtime_ns, stamp.st_mode)
        assert private_read(snapshot) == archived

    # A missing check, a partial write, or a corrupt signature cannot turn a
    # consumed job into another measurement. Restore only our own fixture.
    signature = envelope["signature_b64"]
    envelope["signature_b64"] = ("A" if signature[0] != "A" else "B") + signature[1:]
    for path, replacement in ((output, None), (output, original[:-1]), (receipt, canonical(envelope))):
        with changed_input(path, replacement):
            witness_cli(*command, "--execute", denied=True)
        unchanged_snapshot()
        assert private_read(claim) == commitment and private_read(receipt) == sealed
        assert private_read(output) == original
    replay = witness_cli(*command, "--execute")
    assert replay == dict(ok=True, preview=False, observed=True, replayed=True)
    unchanged_snapshot()
    assert witness_cli(*command, "--execute", "--wait-ready-seconds", "10") == replay
    unchanged_snapshot()
    assert private_read(output) == original and private_read(claim) == commitment and private_read(receipt) == sealed
    check = json.loads(original)
    assert set(check) == {"observation", "signature"}
    observation = check["observation"]
    assert set(observation) == {"challenge_id", "witness_key", "at", "wake_ms", "burst_ms",
                                "deadline_ms", "samples", "pos_signature"}
    assert observation["witness_key"] == public["witness_key"]
    assert all(set(sample) == {"piece", "leaf", "siblings"} for sample in observation["samples"])
    assert list(state.parent.iterdir()) == [state]
    allowed = {"observer.pk8", "witness.pk8", "public.json", "trust.json", "standing.scap", "epoch.key",
               "metainfo.torrent", assignment.name, ready.name, claim.name, output.name, receipt.name, snapshot.name}
    assert {path.name for path in state.iterdir()} == allowed
    assert all(path.is_file() and not path.is_symlink() for path in state.iterdir())
    # The check's atomic rename is the recipient's signal to read both files.
    publish(channel / f"receipt-{i}.json", sealed)
    publish(channel / f"check-{i}.json", original)
    return check


def wait_for_wallet(wallet, member, independent, schedule, checkpoint, library, fund, plan, received=None):
    from mycelium_reward_renewal import scheduled_authorities

    with ExitStack() as servers:
        def start_renewal():
            state, proc = schedule
            assert len(checks) == 2 and proc.wait(timeout=10) == 0
            checkpoint("before_renewal")
            # Move the private test roles out of the exchange before the
            # profile issuer receives any key. Never send it to the wallet.
            root = state / "rotation"
            (channel / "rotation").rename(root)
            return servers.enter_context(scheduled_authorities(
                DAEMON.with_name("mycelium-renewald"), root, member / "profile", state, channel))

        verify = None
        funding = None
        planned = None
        pre_consent_transfers = None
        if independent:
            channel, witnesses = independent
        deadline = time.monotonic() + (240 if independent else 150)
        checks = []
        try:
            while not (member/"ready").exists():
                if time.monotonic() > deadline:
                    raise TimeoutError("service rehearsal timed out")
                assert wallet.poll() is None, "test recipient exited early"
                if plan and not planned and (channel / "planning.request.ready").is_file():
                    assert not checks and not funding
                    planned = plan()
                if planned and pre_consent_transfers is None and (channel / "consent.request.ready").is_file():
                    assert not checks and not funding
                    pre_consent_transfers = consent_service(member, channel, planned[1], received)
                if fund and not funding and (channel / "funding.request.ready").is_file():
                    assert not checks and (pre_consent_transfers is not None) == bool(planned) == bool(plan)
                    funding = fund(planned, pre_consent_transfers)
                    if planned:
                        library.expect_offer(member_report(planned[1], accepted=True))
                if independent and len(checks) < 2:
                    i = len(checks)
                    if (channel / f"ready-{i}").is_file():
                        assert not fund or funding, "witness requested before funding"
                        checks.append(observe(channel, i, *witnesses[i]))
                if schedule and not verify and (channel / "schedule.ready").exists():
                    verify = start_renewal()
                    if library:
                        checkpoint("during_renewal")
                        library.verify_renewal(wallet, deadline)
                        checkpoint("library_renewed")
                time.sleep(.1)
            assert len(checks) == (2 if independent else 0)
            assert bool(verify) == bool(schedule)
            assert (pre_consent_transfers is not None) == bool(planned) == bool(plan)
            assert bool(funding) == bool(fund)
            return checks, verify() if verify else {}, funding
        except BaseException:
            wallet.kill()
            raise


def check_pack(grant, env, observations):
    """Reconstruct the middle episode's BEP 52 root independently of Mycelium."""
    episodes = json.loads(env["MYCELIUM_SERVICE_PACK"])
    size = grant["size_bytes"]
    assert [item["size"] for item in episodes] == [1031, size, 2003]
    selection = grant["pack"]
    assert selection == {"file_index": 1, "first_piece": 1, "file_count": 3,
                         "total_bytes": 1031 + size + 2003}
    middle = episodes[selection["file_index"]]
    assert grant["edition_id"] == middle["sha256"] == env["MYCELIUM_SERVICE_SHA256"]
    assert middle["object_id"] == env["MYCELIUM_SERVICE_OBJECT"]
    assert middle["path"] == env["MYCELIUM_SERVICE_PATH"]
    piece = grant["piece_bytes"]
    assert piece >= BLOCK and piece & (piece - 1) == 0
    count = (size + piece - 1) // piece
    with Path(middle["path"]).open("rb") as stream:
        leaves = [hashlib.sha256(chunk).digest() for chunk in iter(lambda: stream.read(BLOCK), b"")]
    for observation in observations:
        samples = observation["samples"]
        assert len({sample["piece"] for sample in samples}) == 8
        for sample in samples:
            local = sample["piece"] - selection["first_piece"]
            assert 0 <= local < count
            assert sample["leaf"] == leaves[local * (piece // BLOCK)].hex()
    # Unused BEP 52 leaves are zero hashes. Hybrid alignment bytes must
    # never contribute to the selected episode's root or reward size.
    leaves.extend([bytes(32)] * ((1 << (len(leaves) - 1).bit_length()) - len(leaves)))
    while len(leaves) > 1:
        leaves = [hashlib.sha256(a + b).digest() for a, b in zip(leaves[::2], leaves[1::2])]
    assert leaves[0].hex() == grant["pieces_root"]
    if "MYCELIUM_SERVICE_BINDINGS_SHA256" in env:
        coverage = grant["coverage_v1"]
        files = coverage["files"]
        # Each neighbor is shorter than one BEP 52 leaf. Check its entire
        # root as well as the independently reconstructed middle root.
        assert len(files) == len(episodes)
        for item, file in zip(episodes, files):
            assert file["edition_id"] == item["sha256"]
            assert file["size_bytes"] == item["size"]
            expected = leaves[0].hex() if item is middle else item["sha256"]
            assert file["pieces_root"] == expected
        ordered = sorted(files, key=lambda f: f["edition_id"])
        assert coverage["budget_id"] == hashlib.sha256(canonical(ordered)).hexdigest()
        assert coverage_rates(grant) == [0, 167, 0]


def coverage_rates(grant):
    """Independently price the real bytes and distribute whole milli-points."""
    files = grant["coverage_v1"]["files"]
    total = sum(f["size_bytes"] for f in files)
    assert total == grant["pack"]["total_bytes"]
    factor = min(12, max(.15, (total / 1024**3) ** .65))
    units = 5 - max(1, grant["verified_at_acceptance"])
    hourly = int(units * 250 * factor + .5)
    shares, remainders = zip(*(divmod(hourly * f["size_bytes"], total) for f in files))
    shares = list(shares)
    order = sorted(range(len(files)), key=lambda i: (-remainders[i], files[i]["edition_id"]))
    for i in order[:hourly - sum(shares)]:
        shares[i] += 1
    assert sum(shares) == hourly
    return shares


def allocation_held(allocate):
    authority_cli(*allocate, "--execute", denied=True)


def provision_assignments(channel, authority, key, allocate, statement):
    """Prove both signed observations are mandatory before exposing a valid bundle."""
    bundle = {}
    for i, stage in enumerate(("opening", "closing")):
        job = channel / f"job-{i}" / f"job-{str(i + 1) * 32}.json"
        bundle[stage] = {"job": json.loads(private_read(job)),
                         "receipt": json.loads(private_read(channel / f"receipt-{i}.json"))}
    proof = authority / f"assignments-{key}.json"
    output = authority / f"reward-{key}.json"
    scope = authority / "reward-trust.json"
    downgraded = json.loads(private_read(scope))
    assert downgraded.pop("require_bound_review") is True
    previous = dict(downgraded)
    assert downgraded.pop("require_assignments") is True
    empty = cli(*statement)["statement"]
    assert empty["reserved_count"] == empty["reserved_mbp"] == empty["pending_mbp"] == 0

    def unchanged():
        assert not output.exists() and cli(*statement)["statement"] == empty

    assert not proof.exists()
    allocation_held(allocate)
    unchanged()
    swapped = {"opening": dict(bundle["opening"], receipt=bundle["closing"]["receipt"]),
               "closing": dict(bundle["closing"], receipt=bundle["opening"]["receipt"])}
    altered = json.loads(canonical(bundle))
    altered["opening"]["job"]["payload"]["endpoint"] = "127.0.0.1:1"
    for invalid in (swapped, altered):
        publish(proof, canonical(invalid))
        allocation_held(allocate)
        unchanged()
        proof.unlink()
    # Even with no proof file, an already initialized ledger must retain its
    # requirement if the operator file is replaced with the legacy schema.
    with changed_input(scope, canonical(downgraded)):
        allocation_held(allocate)
    unchanged()
    publish(proof, canonical(bundle))
    # Even with both genuine receipts and v2 review, the original ledger
    # cannot be opened with a policy that also allows unbound approvals.
    with changed_input(scope, canonical(previous)):
        allocation_held(allocate)
    unchanged()
    return proof


@contextmanager
def separate_issuer(suite, public, channel, scheduled, integrated, batch, *, received=False):
    with tempfile.TemporaryDirectory(prefix="myissuer-", dir="/tmp") as work:
        state = Path(work).resolve() / "award-lab"
        state.mkdir(mode=0o700)
        proc = start(suite, state, "issuer", LAB_SETTLER_PUBLIC=public, MYCELIUM_WITNESS_EXCHANGE=str(channel),
                     LAB_JOB_COMMAND=str(DAEMON.resolve(strict=True)),
                     LAB_SCHEDULED_REWARD=str(int(scheduled)), MYCELIUM_INTEGRATED_REWARD=str(int(integrated)),
                     MYCELIUM_BATCH_REWARD=str(int(batch)), MYCELIUM_SERVICE_RECEIVED=str(int(received)))
        try:
            deadline = time.monotonic() + 30
            while not (state / "public.ready").exists():
                assert proc.poll() is None and time.monotonic() < deadline, "synthetic issuer unavailable"
                time.sleep(.05)
            key = private_read(state / "public").decode()
            assert key != public and len(base64.urlsafe_b64decode(key + "=")) == 32
            yield state, key, proc
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=10)


def collect_evidence(reviewer, key, pair, originals, seconds, witnesses):
    """Only public operator pins, archived jobs and verbatim witness reports cross this boundary."""
    with tempfile.TemporaryDirectory(prefix="myco-", dir="/tmp") as work:
        root = Path(work).resolve()
        collector = root / "collector"
        collector.mkdir(mode=0o700)
        evidence = collector / f"evidence-{key}"
        archive = collector / f"collection-{key}.json"
        jobs = {side: boundary["job"] for side, boundary in pair.items()}
        publish(archive, canonical(jobs))
        for name in ("reward-trust.json", "rewards-policy.json"):
            publish(collector / name, private_read(reviewer / name))
        reports = {}
        expected = {f"assignments-{key}.json": canonical(pair)}
        for side, (check, receipt) in originals.items():
            job_id = jobs[side]["payload"]["id"]
            reports[side] = (collector / f"check-{job_id}.json", collector / f"receipt-{job_id}.json")
            publish(reports[side][0], check)
            publish(reports[side][1], receipt)
            expected[f"{side}-{key}.json"] = check

        def snapshot():
            assert list(root.iterdir()) == [collector]
            files = {}
            for path in collector.rglob("*"):
                info = path.lstat()
                if path == evidence:
                    assert stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and info.st_mode & 0o077 == 0
                    data = None
                else:
                    data = private_read(path)
                files[path] = (info.st_ino, info.st_mtime_ns, data)
            return files

        cmd = [DAEMON, "collect-rescue", "--collector", collector, "--id", key]
        role = dict(cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    env=dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root)))
        denials = 0

        def success(code, stdout, stderr, *, preview=False, replayed=False):
            assert code == 0 and not stderr, "collection failed or printed diagnostics"
            target = dict(ok=True, preview=preview, collected=not preview, replayed=replayed,
                          observed_seconds=seconds)
            assert canonical(json.loads(stdout)) == canonical(target)

        def unchanged(*, deny=False, preview=False):
            nonlocal denials
            before = snapshot()
            result = subprocess.run(cmd if preview else [*cmd, "--execute"], **role, timeout=5)
            assert snapshot() == before, "collector modified private state"
            if deny:
                assert result.returncode == 1 and not result.stdout
                assert result.stderr == b"myceliumd: rescue collection held\n"
                denials += 1
            else:
                success(result.returncode, result.stdout, result.stderr, preview=preview, replayed=not preview)

        opening, closing = reports["opening"], reports["closing"]
        swapped = dict(opening=jobs["closing"], closing=jobs["opening"])
        for path, replacement in ((archive, canonical(swapped)),
                                  (opening[0], private_read(closing[0])),
                                  (closing[1], private_read(opening[1])),
                                  (closing[0], private_read(closing[0]) + b"\n")):
            with changed_input(path, replacement):
                unchanged(deny=True)
        # Reject mixed roles without bringing any real key or wallet into the collector.
        for name in ("issuer.pk8", "wallet.sqlite"):
            extra = collector / name
            publish(extra, b"synthetic role marker")
            unchanged(deny=True)
            extra.unlink()
        with changed_input(closing[1], None):
            unchanged(deny=True, preview=True)
        unchanged(preview=True)
        inputs = snapshot()
        assert len(inputs) == 7 and not evidence.exists()

        # Simulate a delayed closing receipt. A missing report is not an
        # incomplete bundle to publish, sign or silently treat as an empty check.
        delayed = root / "delayed"
        closing[1].rename(delayed)
        with subprocess.Popen([*cmd, "--execute", "--wait-seconds", "10"], **role) as child:
            try:
                time.sleep(.25)
                assert child.poll() is None and not evidence.exists()
                assert set(collector.iterdir()) == inputs.keys() - {closing[1]}
                delayed.rename(closing[1])
                stdout, stderr = child.communicate(timeout=12)
                success(child.returncode, stdout, stderr)
            finally:
                if child.poll() is None:
                    child.kill()
        after = snapshot()
        assert set(after) == inputs.keys() | {evidence} | {evidence / name for name in expected}
        assert all(after[path] == item for path, item in inputs.items())
        unchanged()
        # A previous success must not bypass validation of the current inputs.
        with changed_input(closing[1], private_read(opening[1])):
            unchanged(deny=True)
        # changed_input republished the original receipt on a new inode.
        restored = snapshot()
        assert restored.keys() == after.keys() and private_read(closing[1]) == originals["closing"][1]
        assert all(restored[path] == item for path, item in after.items() if path != closing[1])
        verified = {name: private_read(evidence / name) for name in expected}
        assert verified == expected, "collector evidence differs from archived jobs or witness results"
        # A separate online collector receives only the three trusted inputs.
        # The offline evidence is an oracle, never a fallback for failed delivery.
        trusted = {name: private_read(collector / name) for name in
                   (archive.name, "reward-trust.json", "rewards-policy.json")}
        states = {side: witness[0] for side, witness in zip(("opening", "closing"), witnesses)}
        fetched, delivery = verify_delivery(
            DAEMON, key, states, trusted, seconds, verified, private_read=private_read,
            publish=publish, changed_input=changed_input, canonical=canonical, witness_cli=witness_cli)
        for name, data in fetched.items():
            publish(reviewer / name, data)
        return denials, delivery


def service_terms(state, issuer, public, independent, service_env):
    """Reconstruct the original member and policy both before and after renewal."""
    channel, witnesses = independent
    policy_bytes = private_read(state / "policy.json")
    terms = json.loads(policy_bytes)["terms"]
    assert terms["issuer_key"] == issuer and terms["authority_key"] == public
    assert terms["witness_keys"] == [pins["witness_key"] for _, pins in witnesses]
    trust = dict(swarm_id=terms["swarm_id"], issuer_key=issuer, authority_key=public,
                 daily_mbp=100, require_assignments=True, require_bound_review=True)
    enrollment = json.loads(private_read(state / "enrollment.json"))
    original = json.loads(private_read(channel / "application/capmail.json"))
    access = original["access"]["payload"]
    probe = json.loads(private_read(state / "probe.json"))
    grant = probe["payload"]
    assert grant["verified_at_acceptance"] == 1
    assert grant["swarm_id"] == trust["swarm_id"] == enrollment["swarm_id"]
    assert original["issuer_key"] == enrollment["issuer_key"] == issuer
    target = {name: access[name] for name in ("profile_id", "member_key", "member_id", "lease_id")}
    assert all(target[k] == enrollment[k] for k in ("member_key", "profile_id"))
    assert all(target[k] == grant[k] for k in ("member_key", "member_id"))
    target.update(swarm_id=trust["swarm_id"], issuer_key=issuer)
    if service_env.get("MYCELIUM_INTEGRATED_REWARD") == "1":
        assert terms["expires_at"] == grant["accepted_at"] + 300 + 2 * 86400
        assert terms["require_coverage"] and terms["posting_allowed"]
        assert target["profile_id"] == service_env["MYCELIUM_SERVICE_PROFILE"]
        if service_env["MYCELIUM_BATCH_REWARD"] == "1":
            assert grant["bonus_limit_mbp"] == 1
            trust.update(funded_mbp=1, batch_only=True)
        else:
            assert "bonus_limit_mbp" not in grant
            trust["funded_mbp"] = 100
    return trust, policy_bytes, original, probe, target


def funding_statement(authority, *, batch=False, committed=None, issued=0):
    budget = 1 if batch else 100
    if committed is None:
        committed = 1 if batch else 8
    report = cli("reward-funding", "--authority", authority)["funding"]
    assert report == dict(budget_mbp=budget, committed_mbp=committed, issued_mbp=issued,
                          remaining_mbp=committed - issued, available_mbp=budget - committed,
                          offers=int(committed > 0))
    return report


def initial_quote(target, grant):
    original = dict(grant)
    original.pop("bonus_limit_mbp", None)
    return dict(target=target, grant=original, latest_qualification=grant["qualified_at"],
                valid_until=grant["accepted_at"] + 90, rate_mbp_per_hour=167)


def batch_summary():
    return dict(ok=True, preview=True, round=1, requests=1, funded_offers=1,
                requested_mbp=8, allocated_mbp=1)


def plan_service(state, issuer, authority, public, independent, service_env, member):
    """Independently reconstruct the capped quote before the member agrees."""
    channel, _ = independent
    assert private_read(channel / "planning.request.ready") == b"1"
    trust, policy_bytes, _, probe, target = service_terms(state, issuer, public, independent, service_env)
    assert trust["batch_only"] and trust["funded_mbp"] == 1
    grant = probe["payload"]
    assert grant["qualified_at"] == grant["accepted_at"] == grant["term_end"] - 180
    offer = json.loads(private_read(channel / "planning.request"))
    assert offer == json.loads(private_read(state / "offer.json"))
    assert offer["quote"] == initial_quote(target, grant)
    operator = ["--authority", authority]
    publish(authority / "reward-trust.json", canonical(trust))
    publish(authority / "rewards-policy.json", policy_bytes)
    assert cli("init-reward-ledger", *operator, "--execute")["initialized"]
    batch_id = uuid4().hex
    policy = json.loads(policy_bytes)
    request = dict(id=batch_id, policy=policy, offers=[offer])
    source = authority / f"batch-{batch_id}.json"
    output = authority / f"plan-{batch_id}.json"
    publish(source, canonical(request))
    command = ["plan-rescue-batch", *operator, "--id", batch_id]
    journal = authority / "allocations.sqlite"
    before = private_read(journal)
    # Both planning modes work with no signing key and leave the journal alone.
    with changed_input(authority / "authority.pk8", None, park=authority.parent):
        altered = dict(offer, quote=dict(offer["quote"], rate_mbp_per_hour=168))
        with changed_input(source, canonical(dict(request, offers=[altered]))):
            authority_cli(*command, "--execute", denied=True)
        assert cli(*command) == batch_summary() and not output.exists()
        applied = dict(batch_summary(), preview=False)
        assert cli(*command, "--execute") == applied
        data = private_read(output)
        assert cli(*command, "--execute") == applied and private_read(output) == data
        assert not list(authority.glob("commitment-*.json"))
        funding_statement(authority, batch=True, committed=0)
        assert private_read(journal) == before

    def digest(document):
        return hashlib.sha256(canonical(document)).hexdigest()

    # Bind the original signed nomination and exact private distribution,
    # including this round and scope. Return only the recipient's own quote.
    nomination = digest(["monarr.mycelium.rescue-batch.v1", batch_id, policy, [offer]])
    quote = dict(offer["quote"], grant=grant)
    plan = dict(id=batch_id, round=1, scope_sha256=digest(trust), request_sha256=nomination,
                cohort_sha256=digest(["monarr.mycelium.rescue-cohort.v1", [target["member_id"]]]),
                plan_sha256="", requested_mbp=8, allocated_mbp=1, quotes=[quote], omitted=[])
    plan["plan_sha256"] = digest(["monarr.mycelium.rescue-distribution.v1", plan])
    quote["batch_plan_sha256"] = plan["plan_sha256"]
    assert canonical(json.loads(data)) == canonical(plan)
    assert not any((channel / name).exists() for name in ("funding.request", "job0.request", "ready-0"))
    publish(channel / "planning.reply", canonical(quote))
    publish(channel / "planning.reply.ready", b"1")
    # Provision the member from independently verified local pins. The offer
    # itself must never be allowed to specify its own trusted authorities.
    publish(member / "profile/reward-trust.json", canonical(trust))
    publish(member / "profile/rewards-policy.json", policy_bytes)
    return batch_id, quote


def member_command(member, *args, refused=None):
    """Keep the CLI on the member's private control socket with no inherited credentials."""
    command = [DAEMON, "--socket", member / "consent.sock", "rewards", *args]
    # Capture every diagnostic, including errors. Never echo the confirmation or private documents.
    try:
        run = subprocess.run(command, cwd=member, stdin=subprocess.DEVNULL, capture_output=True, timeout=10,
                             env=dict(PATH="/usr/bin:/bin", HOME=str(member.parent), TMPDIR=str(member.parent)))
    except subprocess.TimeoutExpired:
        raise TimeoutError("private member CLI timed out") from None
    assert not run.stderr and run.returncode == int(refused is not None), "unexpected private member CLI status"
    reply = json.loads(run.stdout)
    if refused:
        assert reply == dict(ok=False, error=refused), "unexpected private offer refusal"
        return
    return reply


def member_report(quote, *, accepted, replay=False, committed_at=None):
    # Compare an allowlist of public terms rather than looking for known secrets.
    grant = quote["grant"]
    terms = {field: grant[field] for field in (
        "edition_id", "info_hash_v1", "size_bytes", "verified_at_acceptance", "qualified_at", "term_end")}
    terms.update(id=grant["reservation_id"], rate_mbp_per_hour=quote["rate_mbp_per_hour"],
                 maximum_mbp=grant["bonus_limit_mbp"],
                 latest_qualification=quote["latest_qualification"], valid_until=quote["valid_until"],
                 limited=True, batch=True, file_index=grant["pack"]["file_index"], files=grant["pack"]["file_count"])
    return dict(ok=True, accepted=accepted, replayed=replay, committed=committed_at is not None,
                committed_at=committed_at, expired=False, term_ended=False, posted=False,
                transfer_started=False, offer=terms)


def member_offer(member, quote, action, *, confirm=None, refused=None, replay=False, committed_at=None):
    args = [action, "--id", quote["grant"]["reservation_id"]]
    if confirm is not None:
        args.extend(["--confirm", confirm])
    reply = member_command(member, *args, refused=refused)
    if refused:
        return
    preview = action == "offer" and not replay
    expected = member_report(quote, accepted=not preview, replay=replay, committed_at=committed_at)
    if preview:
        token = reply["offer"]["confirmation_sha256"]
        assert len(token) == 64 and all(c in "0123456789abcdef" for c in token)
        expected["offer"]["confirmation_sha256"] = token
    assert canonical(reply) == canonical(expected), "private member command returned unexpected fields or terms"
    return expected["offer"].get("confirmation_sha256")


def consent_service(member, channel, quote, received=None):
    """Only the authenticated member can turn this final capped offer into an acceptance."""
    assert private_read(channel / "consent.request.ready") == b"1"
    data = private_read(channel / "consent.request")
    offer = json.loads(data)
    assert offer == json.loads(private_read(channel / "planned.reply")) and offer["quote"] == quote
    key = quote["grant"]["reservation_id"]
    assert len(key) == 32 and all(c in "0123456789abcdef" for c in key)
    profile = member / "profile"
    pins = profile / "reward-trust.json"
    trust = json.loads(private_read(pins))
    terms = profile / f"offer-{key}.json"
    accepted = profile / f"acceptance-{key}.json"
    control = ["--socket", member / "consent.sock"]
    status = cli(*control, "status")
    assert status["local_only"] and status["profile_id"] == quote["target"]["profile_id"]
    assert status["capmail"]["authenticated"] and status["capmail"]["scopes"] == ["reward"]
    assert not any(status[k] for k in ("storage_ready", "peer_configured", "local_receive_authorized"))
    transfers = cli(*control, "transfers")
    assert transfers["next"] is None and len(transfers["transfers"]) == 3
    assert all(t["state"] == "verified" and t["received"] is (received is not None)
               for t in transfers["transfers"])
    if received is not None:
        assert {t["id"] for t in transfers["transfers"]} == {b["id"] for b in received.bindings}
    request = partial(member_offer, member, quote)

    def listing(*args, visible=True, signed=False):
        reply = member_command(member, "offers", *args)
        rows = [member_report(quote, accepted=signed)] if visible else []
        expected = dict(ok=True, offers=rows, next=None, transfer_started=False, posted=False)
        assert canonical(reply) == canonical(expected), "unexpected private offer listing or exposed fields"

    # Discover an offer without its ID, an acceptance or a confirmation token.
    listing(visible=False)
    publish(terms, data)
    listing()
    request("accept", confirm=hashlib.sha256(canonical(offer)).hexdigest(), refused="reward_preview_required")
    listing("--after", key, visible=False)
    member_command(member, "offers", "--after", "invalid", refused="invalid_cursor")
    altered = dict(offer, quote=dict(quote, rate_mbp_per_hour=quote["rate_mbp_per_hour"] + 1))
    with changed_input(terms, canonical(altered)):
        listing(visible=False)
    assert not accepted.exists() and cli(*control, "transfers") == transfers
    policy_path = profile / "rewards-policy.json"
    policy = json.loads(private_read(policy_path))
    changed = dict(policy, terms=dict(policy["terms"], swarm_daily_mbp=policy["terms"]["swarm_daily_mbp"] - 1))
    with changed_input(policy_path, canonical(changed)):
        request("offer", refused="invalid_reward_signature")
    # A preview must survive browsing the list, but a second preview replaces it.
    old = request("offer")
    with changed_input(pins, canonical(dict(trust, daily_mbp=trust["daily_mbp"] - 1))):
        request("accept", confirm=old, refused="reward_preview_required")
    token = request("offer")
    assert token != old
    request("accept", confirm=old, refused="reward_preview_required")
    assert not accepted.exists()
    listing()
    request("accept", confirm=token)
    signed = private_read(accepted)
    acceptance = json.loads(signed)
    assert acceptance["offer"] == offer and acceptance["scope_sha256"] == hashlib.sha256(canonical(trust)).hexdigest()
    inode = accepted.stat().st_ino
    listing(signed=True)
    request("accept", confirm=token, replay=True)
    request("offer", replay=True)
    assert private_read(accepted) == signed and accepted.stat().st_ino == inode
    assert private_read(terms) == data and cli(*control, "transfers") == transfers
    assert not any((channel / name).exists() for name in ("funding.request", "job0.request", "ready-0"))
    publish(channel / "consent.reply", signed)
    publish(channel / "consent.reply.ready", b"1")
    return transfers


def verify_member_commitment(member, quote, transfers, signed):
    """Require the private member CLI to authenticate the funding receipt before any witness starts."""
    key = quote["grant"]["reservation_id"]
    profile = member / "profile"
    source = profile / f"acceptance-{key}.json"
    acceptance = private_read(source)
    receipt = profile / f"commitment-{key}.json"
    commitment = json.loads(signed)
    request = partial(member_offer, member, quote, "commitment")
    request(refused="reward_offer_held")
    publish(receipt, signed)
    for change, code in [
        (dict(scope_sha256="0" * 64), "reward_offer_held"),
        (dict(maximum_mbp=2), "reward_funding_held"),
        (dict(signature=json.loads(acceptance)["member_signature"]), "invalid_reward_signature"),
    ]:
        with changed_input(receipt, canonical(dict(commitment, **change))):
            request(refused=code)
    inode = receipt.stat().st_ino
    for _ in range(2):
        request(committed_at=commitment["committed_at"])
        assert private_read(receipt) == signed and receipt.stat().st_ino == inode
        assert private_read(source) == acceptance
    assert cli("--socket", member / "consent.sock", "transfers") == transfers


def fund_service(state, issuer, authority, public, independent, service_env, member, planned, pre_consent_transfers):
    """Hold the maximum before any service and return only the signed commitment to the member."""
    channel, _ = independent
    assert private_read(channel / "funding.request.ready") == b"1"
    trust, policy_bytes, _, probe, target = service_terms(state, issuer, public, independent, service_env)
    batch = bool(planned)
    assert bool(trust.get("batch_only")) == batch
    grant = probe["payload"]
    key = grant["reservation_id"]
    assert len(key) == 32 and all(c in "0123456789abcdef" for c in key)
    assert grant["qualified_at"] == grant["accepted_at"] == grant["term_end"] - 180
    check_pack(grant, service_env, ())
    request = private_read(channel / "funding.request")
    acceptance = json.loads(request)
    original = json.loads(private_read(state / "offer.json"))
    assert original["quote"] == initial_quote(target, grant)
    offer = acceptance["offer"]
    output = authority / f"commitment-{key}.json"
    operator = ["--authority", authority]
    if batch:
        batch_id, planned_quote = planned
        assert acceptance == json.loads(private_read(channel / "consent.reply"))
        assert acceptance["scope_sha256"] == hashlib.sha256(canonical(trust)).hexdigest()
        assert private_read(authority / "reward-trust.json") == canonical(trust)
        assert private_read(authority / "rewards-policy.json") == policy_bytes
        assert offer == json.loads(private_read(state / "planned.json"))
        assert offer["issuer_signature"] != original["issuer_signature"]
        assert offer["quote"] == planned_quote and planned_quote["grant"] == grant
        assert private_read(channel / "planning.reply") == canonical(planned_quote)
        path = authority / f"acceptances-{batch_id}.json"
        publish(path, canonical([acceptance]))
        fund = ["fund-rescue-batch", *operator, "--id", batch_id]
        preview = dict(batch_summary(), replayed=False)
        executed = dict(preview, preview=False)
    else:
        assert "scope_sha256" not in acceptance and pre_consent_transfers is None
        assert offer == original and grant == original["quote"]["grant"]
        publish(authority / "reward-trust.json", canonical(trust))
        publish(authority / "rewards-policy.json", policy_bytes)
        path = authority / f"acceptance-{key}.json"
        publish(path, request)
        assert cli("init-reward-ledger", *operator, "--execute")["initialized"]
        fund = ["fund-rescue", *operator, "--id", key]
        preview = dict(ok=True, preview=True, funded=False, replayed=False,
                       rate_mbp_per_hour=167, maximum_mbp=8)
        executed = dict(preview, preview=False, funded=True)

    journal = authority / "allocations.sqlite"
    empty = private_read(journal)

    def deny(document):
        with changed_input(path, canonical([document] if batch else document)):
            authority_cli(*fund, "--execute", denied=True)

    if batch:
        # The original signed nomination, a different plan or a higher
        # maximum cannot be substituted for the member's accepted terms.
        deny(dict(acceptance, offer=original))
        for changed in (dict(planned_quote, batch_plan_sha256="0" * 64),
                        dict(planned_quote, grant=dict(grant, bonus_limit_mbp=2))):
            deny(dict(acceptance, offer=dict(offer, quote=changed)))
        with changed_input(path, canonical([])):
            authority_cli(*fund, "--execute", denied=True)
        publish(authority / f"acceptance-{key}.json", request)
        authority_cli("fund-rescue", *operator, "--id", key, "--execute", denied=True)
    quote = dict(offer["quote"], rate_mbp_per_hour=168)
    deny(dict(acceptance, offer=dict(offer, quote=quote)))
    forged = dict(acceptance, member_signature=offer["issuer_signature"])
    deny(forged)
    assert cli(*fund) == preview
    assert not output.exists()
    funding_statement(authority, batch=batch, committed=0)
    assert private_read(journal) == empty
    assert cli(*fund, "--execute") == executed
    signed = private_read(output)
    commitment = json.loads(signed)
    assert commitment["acceptance_sha256"] == hashlib.sha256(canonical(acceptance)).hexdigest()
    assert commitment["scope_sha256"] == hashlib.sha256(canonical(trust)).hexdigest()
    assert commitment["maximum_mbp"] == (1 if batch else 8)
    assert grant["accepted_at"] <= commitment["committed_at"] < offer["quote"]["valid_until"]
    # An existing hold must never turn a different acceptance into a replay.
    held = private_read(journal)
    deny(forged)
    if batch:
        # Simulate a crash before delivery. Replay must recover the exact
        # commitment, with no new hold and no second journal write.
        output.rename(authority / "undelivered.json")
        assert cli(*fund) == dict(preview, replayed=True) and not output.exists()
    assert cli(*fund, "--execute") == dict(executed, replayed=True)
    assert private_read(output) == signed
    assert private_read(journal) == held
    before = funding_statement(authority, batch=batch)
    assert not (authority / f"reward-{key}.json").exists()
    if batch:
        verify_member_commitment(member, planned_quote, pre_consent_transfers, signed)
        assert private_read(journal) == held and private_read(output) == signed
    assert not any((channel / name).exists() for name in ("job0.request", "ready-0", "responses"))
    if batch:
        # The offline issuer gets signed consent and the commitment, never
        # the budget key, journal or a member's local credentials.
        reviewer = state / "reviewer"
        assert {p.name for p in reviewer.iterdir()} == {"issuer.pk8"}
        for name, data in (("reward-trust.json", canonical(trust)), ("rewards-policy.json", policy_bytes),
                           (f"acceptance-{key}.json", request), (f"commitment-{key}.json", signed)):
            publish(reviewer / name, data)
    publish(channel / "funding.reply", signed)
    publish(channel / "funding.reply.ready", b"1")
    return before


def stage_review(state, issuer, authority, public, member, key, independent, service_env, checks, scheduled):
    """Model the operator's decision for this synthetic, single-interval fixture only."""
    channel, witnesses = independent
    reviewer = state / "reviewer"
    assert not any((member / name).exists() for name in ("review.json", "reward-trust.json", "rewards-policy.json"))
    assert not any(list(root.rglob("issuer.pk8")) for root in (authority, member, channel))
    trust, policy_bytes, original, probe, target = service_terms(state, issuer, public, independent, service_env)
    expected = {"issuer.pk8"}
    if trust.get("batch_only"):
        expected.update(("reward-trust.json", "rewards-policy.json", f"acceptance-{key}.json", f"commitment-{key}.json"))
        assert private_read(reviewer / "reward-trust.json") == canonical(trust)
        assert private_read(reviewer / "rewards-policy.json") == policy_bytes
        assert private_read(reviewer / f"acceptance-{key}.json") == private_read(channel / "funding.request")
        assert private_read(reviewer / f"commitment-{key}.json") == private_read(channel / "funding.reply")
        for i in range(2):
            job_id = str(i + 1) * 32
            expected.update((f"draft-{job_id}.json", f"job-{job_id}.json"))
            signed = private_read(reviewer / f"job-{job_id}.json")
            assert signed == private_read(state / f"job{i}.json") == private_read(channel / f"job{i}.reply")
            issued = json.loads(signed)["payload"]
            issued["approval"] = issued["approval"]["payload"]
            assert issued == json.loads(private_read(reviewer / f"draft-{job_id}.json"))
    assert {p.name for p in reviewer.iterdir()} == expected
    policy = json.loads(policy_bytes)
    grant = probe["payload"]
    assert grant["reservation_id"] == key
    if scheduled:
        assert not (channel / "renewal-application").exists()
        assert private_read(channel / "application/capmail.json") == private_read(member / "profile/capmail.json")
        renewed = json.loads(private_read(member / "profile/renewal-active.json"))["config"]
    else:
        active = private_read(channel / "renewal-application/capmail.json")
        assert active == private_read(member / "profile/capmail.json")
        renewed = json.loads(active)
    access = original["access"]["payload"]
    successor = renewed["access"]["payload"]
    assert original["issuer_key"] == renewed["issuer_key"] == issuer
    assert original["access"]["signature_b64"] != renewed["access"]["signature_b64"]
    assert successor["lease_id"] != access["lease_id"] and successor["scopes"] == ["reward"]
    assert dict(access, lease_id=successor["lease_id"]) == successor
    for field in ("genesis", "certificate"):
        assert original["membership"][field] == renewed["membership"][field]
    for document, authorization in ((original, access), (renewed, successor)):
        proofs = document["membership"]["subnet_attestations"]
        assert len(proofs) == 3
        assert all(p["payload"] == dict(lease_id=authorization["lease_id"],
                                       member_cert_id=authorization["member_id"],
                                       subnet={"V4": [8, 8, 8]}) for p in proofs)

    # Reconstruct the signed pair from the issuer's archive and original witness
    # files. The allocator receives its own bundle separately via the exchange.
    pair = {}
    originals = {}
    for i, side in enumerate(("opening", "closing")):
        witness, pins = witnesses[i]
        job = json.loads(private_read(state / f"job{i}.json"))
        assignment = job["payload"]
        job_id = str(i + 1) * 32
        assert assignment["id"] == job_id and assignment["target"] == target
        assert assignment["policy"] == policy and assignment["approval"] == probe
        assert assignment["observer_key"] == pins["observer_key"] and assignment["witness_key"] == pins["witness_key"]
        assert job == json.loads(private_read(witness / f"job-{job_id}.json"))
        assert assignment["metainfo_sha256"] == hashlib.sha256(private_read(witness / "metainfo.torrent")).hexdigest()
        manifest = private_read(channel / "responses" / job_id / "manifest.json")
        assert assignment["manifest_sha256"] == hashlib.sha256(manifest).hexdigest()
        if service_env.get("MYCELIUM_SERVICE_RECEIVED") == "1":
            assert private_read(member / "published.json") == manifest
            assert private_read(member / "published.torrent") == private_read(witness / "metainfo.torrent")
        standing = json.loads(private_read(witness / "trust.json"))
        assert assignment["governance_digest"] == standing["governance_digest"]
        assert assignment["revocation_delta_seq"] == standing["revocation_delta_seq"] == 0
        original = private_read(witness / f"check-{job_id}.json")
        assert json.loads(original) == checks[i]
        receipt = private_read(witness / f"receipt-{job_id}.json")
        originals[side] = (original, receipt)
        pair[side] = dict(job=job, receipt=json.loads(receipt))

    opening, closing = (c["observation"] for c in checks)
    seconds = closing["at"] - opening["at"]
    assert 24 <= seconds <= 3600 and grant["size_bytes"] == 65 * 1024**2 + 73
    check_pack(grant, service_env, (opening, closing))
    amount = coverage_rates(grant)[grant["pack"]["file_index"]] * seconds // 3600
    if trust.get("batch_only"):
        assert amount > grant["bonus_limit_mbp"] == 1
        amount = grant["bonus_limit_mbp"]
    first = pair["opening"]["job"]["payload"]
    approved = int(time.time())
    assert approved > closing["at"]
    decision = dict(id=key, target=target, grant=grant, prior_service_seconds=0, authorized_mbp=amount,
                    approved_at=approved, valid_until=closing["at"] + 120,
                    continuously_authorized=True, reviewed_full_edition=True, service_confirmed=True,
                    opening_job_id=first["id"], closing_job_id=pair["closing"]["job"]["payload"]["id"],
                    manifest_sha256=first["manifest_sha256"], metainfo_sha256=first["metainfo_sha256"],
                    governance_digest=first["governance_digest"], revocation_delta_seq=0)
    if "funded_mbp" in trust:
        assert private_read(authority / "reward-trust.json") == canonical(trust)
        assert private_read(authority / "rewards-policy.json") == policy_bytes
        signed = private_read(authority / f"commitment-{key}.json")
        assert signed == private_read(channel / "funding.reply")
        assert json.loads(signed)["committed_at"] <= first["issued_at"] <= opening["at"]
    else:
        publish(authority / "reward-trust.json", canonical(trust))
        publish(authority / "rewards-policy.json", policy_bytes)
    if not trust.get("batch_only"):
        publish(reviewer / "reward-trust.json", canonical(trust))
        publish(reviewer / "rewards-policy.json", policy_bytes)
    collection_denials, delivery = collect_evidence(reviewer, key, pair, originals, seconds, witnesses)
    publish(reviewer / f"decision-{key}.json", canonical(decision))
    denied = verify_review(DAEMON, reviewer, key, amount)
    review = exchange(reviewer / f"review-{key}.json", authority / f"review-{key}.json")
    assert review["award"]["lease_id"] == access["lease_id"]
    assert review["award"]["profile_id"] == successor["profile_id"]
    return trust, review, denied, collection_denials, delivery


def reopen_wallet(stack, suite, member, step):
    # No issuer, witness, measurement or broker environment is available to
    # these recipients. Both have to recover the profile and authenticate.
    process = stack.enter_context(start(suite, member, "wallet_restart", LAB_WALLET_STEP=step))
    stack.callback(lambda: process.kill() if process.poll() is None else None)
    deadline = time.monotonic() + 15
    while not (member / f"{step}.ready").exists():
        assert process.poll() is None, "fresh wallet login failed"
        assert time.monotonic() < deadline, "fresh wallet login timed out"
        time.sleep(.05)
    return process, ["--socket", member / f"{step}.socket", "rewards"]


def exercise(suite, authority, member, measured, service_env, independent=None, *,
             scheduled=False, checkpoint=None, library=None, batch=False, wallet_service=False,
             corrections=False, received=None):
    assert received is None or (wallet_service and checkpoint is None)
    assert not corrections or wallet_service
    assert not wallet_service or batch
    assert not batch or library
    if library:
        assert scheduled
        service_env = dict(service_env, MYCELIUM_INTEGRATED_REWARD="1", MYCELIUM_BATCH_REWARD=str(int(batch)))
    assert not scheduled or independent
    assert bool(independent) == bool(checkpoint or received)
    with start(suite, authority, "settler") as prepare:
        assert prepare.wait(timeout=15) == 0
    public = (authority/"public").read_text()
    assert len(base64.urlsafe_b64decode(public+"=")) == 32
    if measured:
        # Keep both observations and the transport's epoch on one UTC day.
        second = time.time() % 86400
        if second > 86400 - (960 if received else 300 if scheduled else 120) or second < 6:
            time.sleep((6 - second) % 86400)
    role = "measured" if measured else "recipient"
    with ExitStack() as stack:
        schedule = None
        fund = None
        plan = None
        if independent:
            if scheduled:
                (independent[0] / "rotation").mkdir(mode=0o700)
            state, issuer, proc = stack.enter_context(
                separate_issuer(suite, public, independent[0], scheduled, bool(library), batch,
                                received=received is not None))
            if scheduled:
                schedule = (state, proc)
            service_env = dict(service_env, MYCELIUM_WITNESS_EXCHANGE=str(independent[0]), LAB_REVIEW_PUBLIC=issuer,
                               LAB_SCHEDULED_REWARD=str(int(scheduled)))
            if library:
                roles = (state, issuer, authority, public, independent, service_env, member)
                fund = partial(fund_service, *roles)
                if batch:
                    plan = partial(plan_service, *roles)
        wallet = stack.enter_context(start(suite, member, role, LAB_SETTLER_PUBLIC=public, **service_env))
        stack.callback(lambda child=wallet: child.kill() if child.poll() is None else None)
        if received is not None:
            # The member process retains its authority in memory. Publish only
            # same-profile broker facts after both transfers have finished.
            facts, checkpoint = received.prepare(stack, wallet, state, issuer, library)
            assert all(k.startswith("MYCELIUM_SERVICE_") and k not in service_env for k in facts)
            service_env.update(facts)
            publish(member / "received.json", canonical(facts))
        checks, timing, funding = wait_for_wallet(wallet, member, independent, schedule, checkpoint, library,
                                                 fund, plan, received)
        key = (member/"ready").read_text()
        assert len(key) == 32 and key.isalnum()
        if independent:
            assert proc.wait(timeout=10) == 0
            checkpoint("renewed")
            trust, review, denied, collection_denials, delivery = stage_review(
                state, issuer, authority, public, member, key, independent, service_env, checks, scheduled)
        else:
            trust = exchange(member/"reward-trust.json", authority/"reward-trust.json")
            assert trust["authority_key"] == public
            exchange(member/"rewards-policy.json", authority/"rewards-policy.json")
            review = exchange(member/"review.json", authority/f"review-{key}.json")
        award = review["award"]
        if library:
            assert award["profile_id"] == library.profile
            assert "mycelium:" + library.binding["id"] == service_env["MYCELIUM_SERVICE_OWNER"]
            assert award["grant"]["edition_id"] == library.digest
        if independent:
            assert trust["require_assignments"] and trust["require_bound_review"] and award["id"] == key
            assert checks == [award["opening"], award["closing"]]
        opening, closing = [award[k]["observation"] for k in ("opening", "closing")]
        service = opening["at"]
        seconds = closing["at"] - service
        expected = 38
        if measured:
            assert 24 <= seconds <= 3600 and award["grant"]["verified_at_acceptance"] == 1
            assert len(opening["samples"]) == len(closing["samples"]) == 8
            assert opening["witness_key"] != closing["witness_key"]
            assert opening["challenge_id"] != closing["challenge_id"]
            size = award["grant"]["size_bytes"]
            assert size == 65 * 1024**2 + 73
            if "MYCELIUM_SERVICE_PACK" in service_env:
                check_pack(award["grant"], service_env, (opening, closing))
            else:
                assert award["grant"].get("pack") is None
            # One holder locks in four extra units. Apply the size factor once.
            rate = (coverage_rates(award["grant"])[award["grant"]["pack"]["file_index"]]
                    if independent else round(4 * 250 * (size / 1024**3) ** 0.65))
            expected = rate * seconds // 3600
            if batch:
                uncapped = expected
                assert uncapped > award["grant"]["bonus_limit_mbp"] == 1
                expected = 1
        assert award["authorized_mbp"] == expected > 0
        date = datetime.fromtimestamp(service, timezone.utc).date().isoformat()
        operator = ["--authority", authority]
        reference = ["--id", key]
        allocate = ["allocate-reward", *operator, *reference]
        statement = ["reward-statement", *operator, "--date", date]
        settle = ["--socket", member/"socket", "rewards"]
        statement_for_mode = partial(funding_statement, authority, batch=batch)
        if funding:
            assert statement_for_mode() == funding
        else:
            assert cli("init-reward-ledger", *operator, "--execute")["initialized"]
        if independent:
            proof = provision_assignments(independent[0], authority, key, allocate, statement)
        assert not cli(*allocate)["reserved"]
        if funding:
            assert statement_for_mode() == funding
        assert cli(*allocate, "--execute")["reserved"]
        assert cli(*allocate, "--execute")["replayed"]
        if funding:
            after_claim = statement_for_mode(issued=expected)
            before_ack = check_service_history(authority, key, seconds, batch=batch, posted=False)
        pending = cli(*statement)["statement"]
        assert pending["pending_mbp"] == expected
        reward = authority / f"reward-{key}.json"
        if independent:
            signed = private_read(reward)
            assert pending["pending_count"] == pending["reserved_count"] == 1
            with changed_input(proof, None):
                allocation_held(allocate)
                assert cli(*statement)["statement"] == pending and private_read(reward) == signed
        delivered = exchange(reward, member/"claim.json")
        if independent:
            assert delivered["award"]["lease_id"] == award["lease_id"]
        (member/"arrived").touch(exist_ok=False)
        if independent:
            assert wallet.wait(timeout=15) == 0
            checkpoint("wallet_offline")
        service_result = None
        if wallet_service:
            from mycelium_wallet_service import settle_wallet
            service_result = settle_wallet(suite, DAEMON, member, key, checkpoint, changed_input,
                                           amount=expected, seconds=seconds, rate=rate)
            assert (member / "complete").read_text() == "balanced"
        else:
            if independent:
                wallet, settle = reopen_wallet(stack, suite, member, "first")
                checkpoint("fresh_login")
            preview = cli(*settle, "settle", *reference)["receipt"]
            assert not preview["posted"] and preview["amount_mbp"] == expected
            assert preview["seconds"] == seconds
            if measured:
                assert preview["supplement_mbp_per_hour"] == rate
            for retry in (False, True):
                if retry and independent:
                    assert wallet.wait(timeout=10) == 0
                    checkpoint("posted_wallet_offline")
                    wallet, settle = reopen_wallet(stack, suite, member, "replay")
                    checkpoint("replay_login")
                receipt = cli(*settle, "settle", *reference, "--post")["receipt"]
                assert receipt["posted"] and receipt["replayed"] == retry and receipt["amount_mbp"] == expected
            if independent:
                checkpoint("replayed")
            assert cli(*settle, "acknowledge", *reference)["acknowledged"]
            assert wallet.wait(timeout=10) == 0 and (member/"complete").read_text() == "balanced"
        if independent:
            checkpoint("acknowledged")
        exchange(member/"ack.json", authority/f"ack-{key}.json")
        record = ["reconcile-reward", *operator, *reference]
        assert not cli(*record)["acknowledged"]
        assert not cli(*record, "--execute")["replayed"]
        assert cli(*record, "--execute")["replayed"]
        report = cli(*statement)["statement"]
        assert report["reserved_count"] == report["acknowledged_count"] == 1
        assert report["reserved_mbp"] == report["acknowledged_mbp"] == expected
        assert report["pending_count"] == report["pending_mbp"] == 0
        result = {"synthetic": True, "separate_hosts": False, "balanced_legs": 2, "statement": report}
        if funding:
            assert statement_for_mode(issued=expected) == after_claim
            service = check_service_history(authority, key, seconds, batch=batch, posted=True)
            result.update(service_before_ack=before_ack, service_after_ack=service,
                          service_read_only=True, service_tamper_checks=4, unknown_claim_denied=True,
                          funding_before_service=funding, funding_after_claim=after_claim,
                          funding_preview_read_only=True, funding_replayed=True,
                          altered_acceptances_denied=6 if batch else 3, verified_before_witnesses=True)
            if batch:
                assert after_claim["issued_mbp"] == 1 and after_claim["remaining_mbp"] == 0
                result.update(batch_only=True, batch_requested_mbp=8, batch_allocated_mbp=1,
                              uncapped_service_mbp=uncapped, batch_plan_digest_verified=True,
                              batch_plan_without_key=True, batch_nomination_tamper_denied=True,
                              fresh_consent_verified=True, missing_consent_denied=True,
                              member_cli_consent=True, altered_offer_policy_denied=True, blind_confirmation_denied=True,
                              changed_authority_limits_denied=True, superseded_preview_denied=True,
                              scoped_consent_replayed=True, member_cli_receipt_verified=True,
                              missing_commitment_denied=True, altered_commitments_denied=3,
                              member_receipt_rechecked=True, member_offer_replies_redacted=True,
                              member_offers_discovered=True, member_offers_cursor_checked=True,
                              tampered_offer_hidden=True, member_offers_preserved_preview=True,
                              accepted_offer_visible=True,
                              member_consent_new_transfers=0,
                              single_funding_denied=True, lost_commitment_recovered=True)
        if independent:
            edition = cli(*statement, *reference)["edition"]
            assert edition == dict(required_files=3, files_with_evidence=1,
                                   edition_bytes=award["grant"]["pack"]["total_bytes"],
                                   edition_rate_mbp_per_hour=rate, full_coverage_seconds=0,
                                   full_acknowledged_seconds=0, reserved_mbp=expected,
                                   acknowledged_mbp=expected)
            result["edition"] = edition
            checkpoint("reconciled")
            assert award["profile_id"] == service_env["MYCELIUM_SERVICE_PROFILE"]
            expected_hash = service_env["MYCELIUM_SERVICE_BINDINGS_SHA256"].encode("ascii")
            for prefix in ("", "first.", "replay."):
                assert private_read(member / f"{prefix}bindings.sha256") == expected_hash
            result.update(timing, signed_seed_bindings=3, binding_checks_after_restart=2,
                          reward_matches_seed_profile=True, changed_owner_answers_denied=6,
                          changed_owner_imports_denied=2, changed_owner_previews_denied=4)
        if measured:
            session = json.loads((member/"session.json").read_bytes())
            assert session["denied_before_post"] and session["reauthenticated"] and session["catalog_conflict_denied"]
            assert session["pre_denial_commit_held"]
            assert session["mailbox"]["revoked"] == (2 if independent else 1) and session["mailbox"]["unexpected"] == 0
            result.update(session, measured_seconds=seconds, distinct_witnesses=2, samples_per_check=8,
                          observation_version=2, seed_bytes=award["grant"]["size_bytes"],
                          original_inode_preserved=True, seed_links=1 if service_env else 2, observer_payload_files=0,
                          supplement_mbp_per_hour=rate, separate_settler_process=True,
                          exact_actor_credit_mbp=expected, replay_added_mbp=0)
            if "MYCELIUM_SERVICE_PACK" in service_env:
                result.update(pack=award["grant"]["pack"], authenticated_piece_reads=6,
                              episode_root_verified=True, rewarded_padding_bytes=0,
                              swapped_bindings_denied=True, wrong_first_piece_denied=True,
                              mixed_episode_challenge_passed=True)
            if independent:
                result.update(edition_shares_mbp_per_hour=coverage_rates(award["grant"]),
                              reviewed_file_roots=3, paid_file_count=1)
                refreshes = list(independent[0].glob("refreshed-*.sha256"))
                assert len(refreshes) == len(checks) == 2
                assert len(list((independent[0] / "responses").glob("answered-*.sha256"))) == len(checks) + 1
                timings = [{k: check["observation"][k] for k in ("wake_ms", "burst_ms", "deadline_ms")}
                           for check in checks]
                assert all(0 <= t["burst_ms"] <= t["deadline_ms"] == 1200 for t in timings)
                result.update(independent_witnesses=len(checks), private_witness_states=2, witness_timings=timings,
                              separate_issuer_process=True, issuer_key_in_recipient=False,
                              original_service_lease_verified=True, post_measurement_issuer_approval=True,
                              renewed_wallet_lease=True, actor_preserved=True, old_grant_denied=True,
                              wallet_process_restarts=4 if wallet_service else 2,
                              fresh_wallet_logins=4 if wallet_service else 2, replay_after_restart=True,
                              scheduled_witnesses=len(checks), ready_timeouts_without_claim=len(checks),
                              scheduled_replays=len(checks), readiness_from_bound_responder=True,
                              wrong_ready_digests_denied=len(checks), collection_denials=collection_denials,
                              collection_preview_read_only=True, delayed_receipt_collected=True,
                              collection_replayed=True, collected_evidence_matched=True, offline_collector_keys_or_wallets=0,
                              funded_jobs_issued_by_cli=2 if batch else 0,
                              funded_job_confirmation_denials=2 if batch else 0,
                              funded_job_replays=2 if batch else 0,
                              observation_delivery=delivery,
                              signed_review_replayed=True, review_denials=denied, review_binds_assignments=True,
                              bound_capmail_refreshes=len(refreshes),
                              manifest_imports=1, manifest_previews=2, unchanged_catalog_cursor=True,
                              conflicting_manifests_denied=2, missing_manifest_denied=True,
                              manifest_replays=3, responder_previews=2, daemon_proofs=2, responder_invalid_inputs_denied=14,
                              responder_revocation_closed_idle_peer=True, interrupted_response_replay_denied=True,
                              concurrent_responses_denied=2, consumed_responses_denied=2,
                              tampered_assignments_denied=2, witness_previews=2,
                              changed_endpoint_pins_denied=2, revoked_targets_denied=2,
                              expired_witness_trust_denied=2, changed_epoch_keys_denied=2,
                              revoked_editions_denied=2, revoked_budgets_denied=2, governance_mismatches_denied=2,
                              witness_connections=2, simultaneous_executions=4, mismatched_job_receipts_denied=2,
                              missing_checks_denied=2, truncated_checks_denied=2,
                              altered_receipts_denied=2, matched_witness_receipts=2,
                              identical_witness_replays=2, award_checks_matched=2,
                              authority_assignments_verified=2, invalid_allocations_denied=5, review_downgrades_denied=1,
                              assignment_downgrades_denied=1, missing_proof_replays_denied=1,
                              invalid_allocation_reserved_mbp=0,
                              witness_outputs_redacted=True)
        if service_result:
            result["wallet_service"] = service_result
        if corrections:
            from mycelium_correction_checks import verify_corrections
            from mycelium_wallet_service import wallet_provider
            with wallet_provider(suite, DAEMON, member, key, changed_input) as authenticated:
                result["corrections"] = verify_corrections(
                    authenticated, state / "reviewer", authority, statement, result, checkpoint,
                    run=authority_cli, read=private_read, publish=publish, changed_input=changed_input)
        if library:
            result["library"] = library.verify_offline()
            result["seed_links_during_measurement"] = result.pop("seed_links")
            result["seed_links"] = library.source.stat().st_nlink
            checkpoint("monarr_restarted")
        if received is not None:
            access = json.loads(private_read(independent[0] / "application/capmail.json"))
            result["handoff"] = received.audit(award, access, library.source, checkpoint)
        return result


def options(argv=None):
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--measured", action="store_true",
                        help="Measure the enrolled seed over SwarmNoise and exercise HTTPS session denial")
    parser.add_argument("--managed", action="store_true",
                        help="Run --measured on a shared storage object served by two MonarrBT tracker jobs")
    parser.add_argument("--pack", action="store_true",
                        help="Run --managed with three episodes and reward only the middle episode")
    parser.add_argument("--independent", action="store_true",
                        help="Run --pack with separate issuer and witness processes, offline review and private signing keys")
    parser.add_argument("--scheduled", action="store_true",
                        help="Run --independent with automatic membership renewal before settlement")
    parser.add_argument("--integrated", action="store_true",
                        help="Fund service before witnessing, then run --scheduled with Monarr importing the episode")
    parser.add_argument("--batch", action="store_true",
                        help="Run --integrated with a reduced batch offer, fresh consent and a one-milli-BP cap")
    parser.add_argument("--wallet-service", action="store_true",
                        help="Settle the measured batch claim through separate production daemon launches")
    parser.add_argument("--corrections", action="store_true",
                        help="Run --wallet-service, then reverse and restore the acknowledged claim")
    parser.add_argument("--received", action="store_true",
                        help="Pay the helper for measured service of a signed episode received and shared onward")
    args = parser.parse_args(argv)
    args.wallet_service = args.wallet_service or args.corrections or args.received
    args.batch = args.batch or args.wallet_service
    args.integrated = args.integrated or args.batch
    args.scheduled = args.scheduled or args.integrated
    args.independent = args.independent or args.scheduled
    args.pack = args.pack or args.independent
    args.managed = args.managed or args.pack
    return args


def main():
    args = options()
    os.umask(0o077)
    binaries = [*COMMON]
    if args.scheduled:
        binaries += ["--bin", "mycelium-renewald"]
    if args.managed:
        binaries += ["--no-default-features", "-p", "monarr-storage", "--bin", "monarr-storaged",
                     "-p", "monarr-bt", "--bin", "monarrbt"]
    if args.integrated:
        binaries += ["-p", "monarr", "--bin", "monarr"]
    subprocess.run([CARGO, "build", *binaries], cwd=ROOT, check=True)
    suite = build_suites("myceliumd")["myceliumd"]
    print(json.dumps(run_built(suite, args), sort_keys=True))


def run_built(suite, args):
    if not __debug__:
        raise RuntimeError("Wallet tests require assertions")
    assert suite.parent.parent.resolve() == DAEMON.parent
    with tempfile.TemporaryDirectory(prefix="mybp-", dir="/tmp") as work:
        paths = [Path(work).resolve()/role/"award-lab" for role in ["operator", "recipient"]]
        for path in paths:
            path.mkdir(mode=0o700, parents=True)
        library = None
        if args.integrated:
            from mycelium_reward_library import RewardLibrary
            library = RewardLibrary(paths[1], private_read)
        if args.received:
            from mycelium_received_rewards import ReceivedSeason
            root = Path(work).resolve()
            received = ReceivedSeason(root, suite, DAEMON, paths[1])
            with independent_witnesses() as independent:
                result = exercise(suite, *paths, True, {"MYCELIUM_SERVICE_RECEIVED": "1"}, independent,
                                  scheduled=True, library=library, batch=True, wallet_service=True,
                                  corrections=args.corrections, received=received)
            result.update(legacy_seed_directory_changes=0, detached_owner_denied=True,
                          missing_approval_denied=True, recheck_after_reattach=True,
                          authenticated_tail_reads=4, legacy_add_denied=True,
                          broker_loss_denied=True, recheck_after_restart=True)
            result["pool"] = json.loads((root / "service-pool.json").read_bytes())
            return result
        pool = (service_pool(Path(work).resolve(), DAEMON.parent, pack=args.pack,
                             checkpointed=args.independent, library=library)
                if args.managed else nullcontext({}))
        witnesses = independent_witnesses() if args.independent else nullcontext()
        with pool as session, witnesses as independent:
            service_env, checkpoint = session if independent else (session, None)
            if args.managed:
                seeds = paths[1] / "profile" / "seeds"
                if args.independent:
                    assert seeds.resolve(strict=True) == seeds and not list(seeds.iterdir())
                else:
                    seeds.mkdir(mode=0o700, parents=True)
                with changes(seeds) as changed:
                    result = exercise(suite, *paths, True, service_env, independent,
                                      scheduled=args.scheduled, checkpoint=checkpoint, library=library, batch=args.batch,
                                      wallet_service=args.wallet_service, corrections=args.corrections)
                    assert not changed() and not list(seeds.iterdir()), "unexpected legacy seed mutation"
                result.update(legacy_seed_directory_changes=0, detached_owner_denied=True,
                              missing_approval_denied=True, recheck_after_reattach=True,
                              authenticated_tail_reads=4, legacy_add_denied=True,
                              broker_loss_denied=True, recheck_after_restart=True)
            else:
                result = exercise(suite, *paths, args.measured, service_env)
        if args.managed:
            result["pool"] = json.loads((Path(work)/"service-pool.json").read_bytes())
        return result


if __name__ == "__main__":
    main()
