"""Reverse then restore an acknowledged batch award in disposable profiles.

All actions go through separate CLI invocations. The only direct wallet
database access is a read-only audit while its daemon is stopped.
"""
from collections import Counter
from contextlib import closing
import hashlib
import json
import os
import re
import sqlite3
import tempfile
import time
from pathlib import Path

from mycelium_handoff_profiles import _rpc
from mycelium_wallet_service import _counts


def _encode(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def _ledger(wallet, actions):
    """Check individual legs so a second mint offset by another debit also fails."""
    assert not os.path.lexists(wallet.socket)
    key, amount = wallet.key, wallet.award["authorized_mbp"]
    account = "USER:" + wallet.award["grant"]["member_id"]
    original = f"rescue:v1:{key}"
    expected = [(original, 0, "SYS:TREASURY_MINT", -amount), (original, 1, account, amount)]
    for action in actions:
        txid = f"rescue:{action}:v1:{key}"
        delta = -amount if action == "reverse" else amount
        expected.extend([(txid, 0, account, delta), (txid, 1, "SYS:CLAWBACK_SINK", -delta)])
    path = wallet.profile / "swarm.db"
    assert path.resolve(strict=True) == path and path.stat().st_nlink == 1
    # Use the stopped test wallet's accounting metadata only. The system
    # SQLite may require a writable shared-memory index to read a nonempty
    # WAL left by the Rust process. Never checkpoint or open the source
    # database with write access, or ignore committed records in the WAL.
    def revision():
        assert not os.path.lexists(wallet.socket)
        current = {}
        for suffix in ("", "-wal"):
            file = path.with_name(path.name + suffix)
            if os.path.lexists(file):
                meta = file.lstat()
                assert file.resolve(strict=True) == file and meta.st_nlink == 1
                assert file.is_file() and meta.st_size <= 16 * 1024**2
                current[file] = (meta.st_ino, meta.st_size, meta.st_mtime_ns)
        assert not os.path.lexists(path.with_name(path.name + "-journal"))
        return current

    before = revision()
    # No seed, library or payload directory is traversed. Only the two
    # named SQLite metadata files can enter the private audit directory.
    with tempfile.TemporaryDirectory(prefix="my-ledger-", dir="/tmp") as work:
        for file in before:
            (Path(work) / file.name).write_bytes(file.read_bytes())
        assert revision() == before
        with closing(sqlite3.connect(Path(work) / path.name)) as db:
            db.execute("PRAGMA query_only=ON")
            assert db.execute("PRAGMA quick_check").fetchall() == [("ok",)]
            assert db.execute("SELECT id,amount,ledger_id FROM swarm_rescue_issued_v1").fetchall() == [
                (key, amount, original)]
            assert db.execute("SELECT count(*) FROM swarm_ledger_tx").fetchone() == (1 + len(actions),)
            actual = db.execute("SELECT tx_id,leg_idx,account_id,delta_mbp FROM swarm_ledger_legs")
            assert sorted(actual) == sorted(expected)
    assert revision() == before


def _issue_progress(wallet, authority, previous, *, run, read, publish):
    """Deliver only signed synthetic progress metadata while the wallet is stopped."""
    assert not os.path.lexists(wallet.socket)
    db = authority / "allocations.sqlite"
    before = read(db)
    files = set(authority.glob("progress-*.json"))
    command = ["issue-progress", "--authority", authority, "--id", wallet.key]
    assert run(*command) == dict(ok=True, preview=True, document=None)
    assert read(db) == before and set(authority.glob("progress-*.json")) == files
    result = run(*command, "--execute")
    assert read(db) == before
    name = result["document"]
    assert result == dict(ok=True, preview=False, document=name)
    assert re.fullmatch(r"progress-[0-9a-f]{64}[.]json", name)
    raw = read(authority / name)
    assert hashlib.sha256(raw).hexdigest() == name[9:-5]
    assert raw != previous
    dest = wallet.profile / "service-progress.json"
    if previous is not None:
        assert read(dest) == previous
        dest.unlink()
    publish(dest, raw)
    assert read(dest) == raw and not dest.samefile(authority / name)
    return raw


def _check_progress(wallet, raw, seconds):
    """Reconstruct the only allowed reply from the short witnessed UTC interval."""
    reply = wallet.cli("progress")
    view = json.loads(raw)["body"]["view"]
    as_of, until = view["as_of"], view["valid_until"]
    start, end = (wallet.award[side]["observation"]["at"] for side in ("opening", "closing"))
    assert type(as_of) is type(until) is int and end <= as_of <= int(time.time()) < until
    assert 0 < end - start <= 3600 and seconds in (0, end - start)
    day = 86400
    assert until - as_of <= day
    monday = as_of - as_of % day - time.gmtime(as_of).tm_wday * day
    years = Counter(time.gmtime(t).tm_year for t in range(start, start + seconds))
    years.setdefault(time.gmtime(as_of).tm_year, 0)
    expected = dict(
        as_of=as_of, valid_until=until,
        service=dict(verified_seconds=seconds, first_watch_at=None, qualifying_months=0, long_service_at=None),
        seconds_15d=seconds, seconds_30d=seconds, seconds_180d=seconds, seconds_365d=seconds,
        years=[dict(year=year, verified_seconds=total) for year, total in sorted(years.items())],
        qualifying_weeks=0, week_seconds=max(0, start + seconds - max(start, monday)),
        ribbons=[], first_watch_remaining_seconds=day - seconds, long_service_remaining_months=12)
    # Exact field and value allowlist, including nested fields. No identity,
    # award, swarm, signature, title, filename, endpoint or wallet metadata.
    assert _encode(view) == _encode(expected)
    assert _encode(reply) == _encode(dict(ok=True, private=True, progress=expected))
    return reply["progress"]["service"]["verified_seconds"]


def _wallet_report(wallet, authority, step, *, read, publish):
    """Sign only the current ledger revision and deliver its metadata to the authority."""
    amount = wallet.award["authorized_mbp"]
    totals = dict(awards=1, issued_mbp=amount, reversed_mbp=amount if step >= 1 else 0,
                  restored_mbp=amount if step == 2 else 0, net_mbp=0 if step == 1 else amount)
    prior = set(wallet.profile.glob("wallet-audit-*.json"))
    preview = dict(ok=True, preview=True, posted=False, document=None, totals=totals)
    assert _encode(wallet.cli("audit-wallet")) == _encode(preview)
    assert set(wallet.profile.glob("wallet-audit-*.json")) == prior
    reply = wallet.cli("audit-wallet", execute=True)
    name = reply["document"]
    assert _encode(reply) == _encode(dict(preview, preview=False, document=name))
    match = re.fullmatch(r"wallet-audit-([0-9a-f]{64})[.]json", name)
    assert match
    path = wallet.profile / name
    raw = read(path)
    assert path not in prior and hashlib.sha256(raw).hexdigest() == match[1]
    assert _encode(wallet.cli("audit-wallet", execute=True)) == _encode(reply)
    assert read(path) == raw and set(wallet.profile.glob("wallet-audit-*.json")) == prior | {path}
    dest = authority / name
    publish(dest, raw)
    assert read(dest) == raw and not dest.samefile(path)
    return dest, match[1], totals


def _apply(wallet, action, order, read, changed_input, card, seconds):
    """Post in one authenticated daemon, recover a lost confirmation in a new one."""
    key, amount = wallet.key, wallet.award["authorized_mbp"]
    path = wallet.profile / f"correction-{action}-{key}.json"
    receipt = wallet.profile / f"correction-ack-{action}-{key}.json"
    actions = [] if action == "reverse" else ["reverse"]
    expected = dict(ok=True, id=key, action=action, amount_mbp=amount, shortfall_mbp=0)
    _ledger(wallet, actions)
    with wallet.open():
        path_card = wallet.profile / "service-progress.json"
        assert read(path_card) == card
        verified = _check_progress(wallet, card, seconds)
        if action == "reverse":
            tampered = json.loads(card)
            tampered["body"]["view"]["service"]["verified_seconds"] += 1
            with changed_input(path_card, _encode(tampered)):
                wallet.cli("progress", refused="service_progress_held")
        altered = json.loads(order)
        altered["review"]["decision"]["reference"] = "a" * 64
        with changed_input(path, _encode(altered)):
            wallet.cli("correct", correction=action, post=True, refused="invalid_reward_signature")
        assert wallet.cli("correct", correction=action) == dict(expected, posted=False, replayed=False)
        wallet.cli("acknowledge-correction", correction=action, refused="reward_correction_held")
        # A previously authenticated preview must not authorize a later post.
        wallet.provider._command(0, denied=True)
        assert _rpc(wallet.socket, "authenticate", ok=False)["error"] == "capmail_access_denied"
        wallet.cli("progress", refused="authentication_required")
        wallet.cli("correct", correction=action, post=True, refused="authentication_required")
        wallet.cli("acknowledge-correction", correction=action, refused="authentication_required")
    assert not receipt.exists()
    _ledger(wallet, actions)
    wallet.provider._command(0, denied=False)
    with wallet.open():
        assert wallet.cli("correct", correction=action, post=True) == dict(expected, posted=True, replayed=False)
        # A previously valid signature cannot outlive the local correction,
        # even while its acknowledgment has yet to reach the authority.
        assert read(path_card) == card
        wallet.cli("progress", refused="service_progress_held")
        wallet.cli("audit-wallet", execute=True, refused="reward_wallet_audit_held")
        assert int(time.time()) < json.loads(card)["body"]["view"]["valid_until"]
    actions.append(action)
    _ledger(wallet, actions)
    raw = read(receipt)
    ack = json.loads(raw)
    assert ack["order_digest"] == hashlib.sha256(_encode(json.loads(order))).hexdigest()
    assert (ack["id"], ack["action"], ack["amount_mbp"]) == (key, action, amount)
    receipt.unlink()  # Only synthetic receipt metadata. Never touch the stored payload.
    with wallet.open():
        assert wallet.cli("correct", correction=action) == dict(expected, posted=True, replayed=True)
        assert not receipt.exists(), "a preview must not repair or issue a confirmation"
        confirmation = dict(ok=True, id=key, action=action, acknowledged=True, amount_mbp=amount)
        # Recover from the committed journal even if the former posting
        # policy and the incoming order file are no longer available.
        with changed_input(wallet.profile / "rewards-policy.json", None), changed_input(path, None):
            for _ in range(2):
                assert wallet.cli("acknowledge-correction", correction=action) == confirmation
                assert read(receipt) == raw
        with changed_input(receipt, b"conflict"):
            wallet.cli("acknowledge-correction", correction=action, refused="reward_document_held")
        assert wallet.cli("correct", correction=action, post=True) == dict(expected, posted=True, replayed=True)
        assert read(receipt) == raw
        if action == "reverse":
            wallet.cli("settle", post=True, refused="reward_correction_held")
            with changed_input(wallet.profile / f"ack-{key}.json", None):
                wallet.cli("acknowledge", refused="reward_correction_held")
        else:
            wallet.cli("correct", correction="reverse", post=True, refused="reward_correction_held")
            wallet.cli("acknowledge-correction", correction="reverse", refused="reward_correction_held")
            assert wallet.cli("settle", post=True)["receipt"]["replayed"]
            assert wallet.cli("acknowledge")["acknowledged"]
    _ledger(wallet, actions)
    assert read(path) == order and read(wallet.profile / "renewal-active.json") == wallet.original
    return raw, verified


def verify_corrections(wallet, reviewer, authority, statement, original, checkpoint, *,
                       run, read, publish, changed_input):
    key, amount = wallet.key, wallet.award["authorized_mbp"]
    assert original["statement"]["acknowledged_mbp"] == amount == 1
    assert original["service_after_ack"]["verified_seconds"] == original["measured_seconds"] > 0
    assert original["funding_after_claim"]["remaining_mbp"] == 0
    for name in (f"reward-{key}.json", f"ack-{key}.json"):
        data = read(authority / name)
        assert read(wallet.profile / name) == data
        publish(reviewer / name, data)
    operator = ["--authority", authority]
    reference = ["--id", key]
    db = authority / "allocations.sqlite"
    for name in ("rewards-policy.json", "reward-trust.json"):
        pins = read(authority / name)
        dest = wallet.profile / name
        if not os.path.lexists(dest):
            publish(dest, pins)
        assert read(dest) == pins and not dest.samefile(authority / name)

    def report(ordered, confirmed):
        excluded = confirmed < 2
        expected = dict(ordered_count=ordered, confirmed_count=confirmed, excluded_count=int(excluded),
                        held_mbp=amount if confirmed == 1 else 0, returned_mbp=amount if confirmed == 2 else 0)
        service, edition = original["service_after_ack"], original["edition"]
        if excluded:
            service = dict(service, confirmed_intervals=0, verified_seconds=0, excluded_intervals=1)
            edition = dict(edition, files_with_evidence=0, excluded_intervals=1)
        before = read(db)
        daily = run(*statement)["statement"]
        assert daily == dict(original["statement"], corrections=expected)
        assert run(*statement, *reference)["edition"] == edition
        assert run("service-statement", *operator, *reference)["service"] == service
        assert run("reward-funding", *operator)["funding"] == original["funding_after_claim"]
        assert before == read(db)
        return dict(daily["corrections"], verified_seconds=service["verified_seconds"],
                    files_with_evidence=edition["files_with_evidence"])

    def invoke(verb, action, *, preview=False, replay=False, denied=False):
        role = ["--reviewer", reviewer] if verb == "review" else operator
        args = [verb + "-correction", *role, *reference, "--action", action]
        if not preview:
            args.append("--execute")
        before = read(db) if preview or denied or replay else None
        response = run(*args, denied=denied)
        if before is not None:
            assert read(db) == before
        if not denied:
            assert response == dict(ok=True, id=key, action=action, amount_mbp=amount,
                                    preview=preview, replayed=replay)

    def review(action):
        decision = reviewer / f"correction-decision-{action}-{key}.json"
        signed = reviewer / f"correction-review-{action}-{key}.json"
        digest = hashlib.sha256(f"synthetic {action} {key}".encode()).hexdigest()
        choice = dict(id=key, action=action, reference=digest, decided_at=int(time.time()))
        publish(decision, _encode(choice))
        with changed_input(decision, _encode(dict(choice, decided_at=wallet.award["approved_at"] - 1))):
            invoke("review", action, denied=True)
        invoke("review", action, preview=True)
        assert not signed.exists()
        invoke("review", action)
        raw = read(signed)
        with changed_input(decision, _encode(dict(choice, reference="b" * 64))):
            invoke("review", action, denied=True)
        invoke("review", action, replay=True)
        assert read(signed) == raw and json.loads(raw)["decision"] == choice
        publish(authority / signed.name, raw)

    def verify_audit(audit, *, denied=False):
        path, digest, totals = audit
        before = read(db), read(path)
        reply = run("verify-wallet", *operator, *reference, "--report-sha256", digest, denied=denied)
        assert (read(db), read(path)) == before
        if not denied:
            assert _encode(reply) == _encode(dict(ok=True, matched=True, posted=False, totals=totals))

    initial = card = _issue_progress(wallet, authority, None, run=run, read=read, publish=publish)
    verified_seconds = []
    audits = []
    stale_denied = 0
    review("reverse")
    results = {}
    for step, action in enumerate(("reverse", "restore"), 1):
        with wallet.open():
            audits.append(_wallet_report(wallet, authority, step - 1, read=read, publish=publish))
        verify_audit(audits[-1])
        if step == 1:
            # Same JSON value with different bytes must fail the document pin.
            path = audits[-1][0]
            with changed_input(path, read(path) + b"\n"):
                verify_audit(audits[-1], denied=True)
        output = authority / f"correction-{action}-{key}.json"
        invoke("order", action, preview=True)
        assert not output.exists()
        invoke("order", action)
        order = read(output)
        output.unlink()
        invoke("order", action, replay=True)
        assert read(output) == order
        if action == "reverse":
            publish(reviewer / output.name, order)
            review("restore")
            # A signed appeal alone cannot return points the wallet never debited.
            invoke("order", "restore", denied=True)
        pending = report(step, step - 1)
        # The original wallet still has the same balance, but the authority
        # has issued a correction and cannot acknowledge it as reconciled.
        verify_audit(audits[-1], denied=True)
        stale_denied += 1
        # An order in transit must never issue a fresh signed progress card.
        existing = set(authority.glob("progress-*.json"))
        before = read(db)
        run("issue-progress", *operator, *reference, "--execute", denied=True)
        assert before == read(db) and existing == set(authority.glob("progress-*.json"))
        with changed_input(authority / f"reward-{key}.json", None):
            run("allocate-reward", *operator, *reference, "--execute", denied=True)
        publish(wallet.profile / output.name, order)
        seconds = original["measured_seconds"] if action == "reverse" else 0
        receipt, verified = _apply(wallet, action, order, read, changed_input, card, seconds)
        verified_seconds.append(verified)
        confirmation = authority / f"correction-ack-{action}-{key}.json"
        publish(confirmation, receipt)
        with changed_input(confirmation, _encode(dict(json.loads(receipt), amount_mbp=amount + 1))):
            invoke("reconcile", action, denied=True)
        invoke("reconcile", action, preview=True)
        assert report(step, step - 1) == pending
        invoke("reconcile", action)
        invoke("reconcile", action, replay=True)
        verify_audit(audits[-1], denied=True)
        stale_denied += 1
        if action == "restore":
            invoke("order", "reverse", denied=True)
            assert run("allocate-reward", *operator, *reference, "--execute")["replayed"]
        results[action] = dict(ordered=pending, confirmed=report(step, step))
        card = _issue_progress(wallet, authority, card, run=run, read=read, publish=publish)
        checkpoint("correction_" + action)
    with wallet.open():
        # Restoration returns the same time but a different ledger revision.
        # Merely checking the current balance would let this old card through.
        with changed_input(wallet.profile / "service-progress.json", initial):
            wallet.cli("progress", refused="service_progress_held")
            wallet.cli("audit-wallet", execute=True, refused="reward_wallet_audit_held")
            assert int(time.time()) < json.loads(initial)["body"]["view"]["valid_until"]
        verified_seconds.append(_check_progress(wallet, card, original["measured_seconds"]))
        audits.append(_wallet_report(wallet, authority, 2, read=read, publish=publish))
    assert audits[0][2]["net_mbp"] == audits[2][2]["net_mbp"] == amount
    verify_audit(audits[0], denied=True)
    stale_denied += 1
    verify_audit(audits[2])
    assert read(wallet.profile / "service-progress.json") == card
    _ledger(wallet, ["reverse", "restore"])
    results["signed_progress"] = dict(verified_seconds=verified_seconds, stale_cards_denied=2, pending_orders_held=2,
                                      tampered_card_denied=True, revoked_sessions_denied=2,
                                      initial_revision_replay_denied=True, private=True, ledger_unchanged=True)
    logins, denied = _counts(wallet.provider)
    assert logins >= 9 and denied >= 2
    assert read(authority / f"reward-{key}.json") == read(reviewer / f"reward-{key}.json")
    assert read(wallet.profile / f"ack-{key}.json") == read(reviewer / f"ack-{key}.json")
    return dict(results, wallet_launches=9, verified_logins=logins, revoked_mailbox_checks=denied,
                wallet_audits_verified=len(audits), stale_wallet_audits_denied=stale_denied,
                stale_reversal_denied=True, premature_restore_denied=True, original_redispatch_denied=True,
                original_repost_and_ack_denied=True, changed_decisions_denied=2, changed_orders_denied=2,
                changed_confirmations_denied=2, orders_recovered=2, confirmations_recovered=2,
                policy_independent_confirmations=2, conflicting_receipts_preserved=2, stale_receipt_refused=True,
                balanced_legs=6, replay_added_mbp=0, additional_issued_mbp=0, restored_mbp=amount)
