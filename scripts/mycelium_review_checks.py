"""Offline issuer CLI checks for the disposable independent reward rehearsal."""

import base64
import json
import os
import stat
import subprocess
import tempfile
from contextlib import contextmanager
from pathlib import Path


def _identity(path):
    info = path.lstat()
    assert stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid()
    assert info.st_nlink == 1 and info.st_mode & 0o077 == 0
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns


def _document(path):
    assert 0 < _identity(path)[2] <= 96 * 1024
    return json.loads(path.read_bytes())


def _create(path, document):
    with path.open("xb") as file:
        os.fchmod(file.fileno(), 0o600)
        file.write(json.dumps(document, sort_keys=True, separators=(",", ":")).encode())


@contextmanager
def _changed(path, replacement=None):
    # Keep the original inode outside the reviewer. Never read or copy its key.
    original = _identity(path)
    with tempfile.TemporaryDirectory(dir=path.parent.parent, prefix="myreview-") as tmp:
        saved = Path(tmp) / "original"
        path.rename(saved)
        try:
            if replacement is not None:
                _create(path, replacement)
            yield
        finally:
            saved.replace(path)
            assert _identity(path) == original


def verify_review(daemon, reviewer, key, amount) -> int:
    """Leave a verified, repeatable signed review and return the denial count."""
    reviewer = Path(reviewer).resolve(strict=True)
    assert reviewer.stat().st_uid == os.getuid() and reviewer.stat().st_mode & 0o077 == 0
    assert len(key) == 32 and all(c in "0123456789abcdef" for c in key)
    command = [Path(daemon).resolve(strict=True), "review-rescue", "--reviewer", reviewer, "--id", key]
    env = dict(PATH="/usr/bin:/bin", HOME=str(reviewer), TMPDIR=str(reviewer))
    output = reviewer / f"review-{key}.json"
    decision = reviewer / f"decision-{key}.json"
    assignments = reviewer / f"assignments-{key}.json"
    trust = reviewer / "reward-trust.json"
    denied = 0

    def snapshot():
        return {p.name: _identity(p) for p in reviewer.iterdir()}

    def run(*, preview=False, deny=False):
        nonlocal denied
        before = snapshot()
        proc = subprocess.run(command if preview else [*command, "--execute"], cwd=reviewer,
                              env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=5)
        after = snapshot()
        if not (preview or deny) and output.name not in before:
            after.pop(output.name)
        assert before == after, "review unexpectedly modified private state"
        if deny:
            assert proc.returncode == 1 and not proc.stdout
            assert proc.stderr == b"myceliumd: rescue review held\n"
            denied += 1
            return
        assert proc.returncode == 0 and not proc.stderr, "review command failed"
        reply = json.loads(proc.stdout)
        assert reply == dict(ok=True, preview=preview, signed=not preview, amount_mbp=amount)

    assert not output.exists()
    inputs = snapshot()
    plan = _document(decision)
    pins = _document(trust)
    assert pins["require_assignments"] is True and plan["id"] == key
    assert plan["authorized_mbp"] == amount > 0
    with _changed(reviewer / "issuer.pk8"):
        run(preview=True)
        run(deny=True)

    # Neither a different issuer nor a change back to unassigned funding is trusted.
    for changed in (dict(pins, issuer_key=plan["target"]["member_key"]),
                    dict(pins, require_assignments=False)):
        with _changed(trust, changed):
            run(deny=True)
    for field, value in (
        ("continuously_authorized", False),
        ("reviewed_full_edition", False),
        ("service_confirmed", False),
        ("authorized_mbp", amount + 1),
        ("revocation_delta_seq", plan["revocation_delta_seq"] + 1),
    ):
        assert plan[field] != value
        with _changed(decision, dict(plan, **{field: value})):
            run(deny=True)

    swapped = _document(assignments)
    swapped["closing"]["receipt"] = swapped["opening"]["receipt"]
    with _changed(assignments, swapped):
        run(deny=True)
    conflict = {"conflict": True}
    _create(output, conflict)
    run(deny=True)
    assert _document(output) == conflict
    output.unlink()

    run()
    signed = _document(output)
    assert set(signed) == {"award", "signature"}
    assert len(base64.urlsafe_b64decode(signed["signature"] + "==")) == 64
    fields = ("id", "grant", "prior_service_seconds", "authorized_mbp", "approved_at", "valid_until",
              "continuously_authorized", "reviewed_full_edition", "service_confirmed")
    expected = {field: plan[field] for field in fields}
    expected.update(lease_id=plan["target"]["lease_id"], profile_id=plan["target"]["profile_id"],
                    member_used_mbp=0, subnet_used_mbp=0, swarm_used_mbp=0)
    for side in ("opening", "closing"):
        expected[side] = _document(reviewer / f"{side}-{key}.json")
    assert signed["award"] == expected
    original = output.read_bytes()
    inputs[output.name] = _identity(output)
    # An existing output cannot excuse invalid evidence on replay.
    with _changed(assignments, swapped):
        run(deny=True)
    run()
    assert output.read_bytes() == original
    assert snapshot() == inputs
    return denied
