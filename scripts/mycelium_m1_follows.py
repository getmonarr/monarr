"""Private local follow, receipt and replay exercises for the M1 driver."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
import socket
import sqlite3
import stat

from mycelium_m1_fixture import pair, rejected_http, retain_log, revoke_during_probe, seed
from verify_mycelium_standalone import changes, inventory, rpc


def commit_args(quote, **changes):
    terms = {"digest": quote["digest"], **quote["plan"], **changes}
    return ["commit", "--request", terms["request_id"], "--confirmation", terms["confirmation"],
            "--digest", terms["digest"]]


def lose_commit_response(endpoint, proxy, send):
    """Forward the signed handshake and commit. Drop only the completed reply."""
    def message(stream):
        headers = bytearray()
        length = None
        while True:
            line = stream.readline(8192)
            assert line.endswith(b"\r\n") and len(headers) < 16384
            headers.extend(line)
            if line == b"\r\n":
                break
            if line.lower().startswith(b"content-length:"):
                length = int(line.split(b":")[1])
        assert length is not None and 0 < length <= 96 * 1024
        body = stream.read(length)
        assert len(body) == length
        return headers + body

    with socket.socket(socket.AF_UNIX) as listener, ThreadPoolExecutor(max_workers=1) as worker:
        listener.settimeout(10)
        listener.bind(str(proxy))
        listener.listen(1)
        pending = worker.submit(send)
        with listener.accept()[0] as client, socket.socket(socket.AF_UNIX) as owner:
            client.settimeout(5)
            owner.settimeout(5)
            owner.connect(str(endpoint))
            with client.makefile("rb") as c, owner.makefile("rb") as d:
                owner.sendall(message(c))
                client.sendall(message(d))
                owner.sendall(message(c))
                dropped = message(d)
                assert b'"kind":"operation"' in dropped
        assert "owner_unavailable" in pending.result(timeout=10)


def check_stopped_state(lab, profile, installations, operators):
    """Check a closed synthetic profile. Never print private values or access a live database."""
    grants = [json.loads((path / "grant.json").read_text())["body"] for path in installations]
    keys = set()
    for directory in installations + operators:
        paths = list(directory.glob("*.pk8"))
        assert len(paths) == 1
        key = paths[0].read_bytes()
        assert key and key not in keys
        keys.add(key)
    journal = profile / "bindings.db"
    # On macOS a clean shutdown can remove the WAL sidecars. Allow SQLite to
    # reopen them on this stopped fixture without creating a missing database.
    with closing(sqlite3.connect(journal.as_uri() + "?mode=rw", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert db.execute("PRAGMA user_version").fetchone() == (2,)
        assert db.execute("SELECT COUNT(*) FROM entries").fetchone() == (0,)
        ops = [json.loads(row[0])["body"] for row in db.execute(
            "SELECT record FROM follow_operations ORDER BY sequence")]
        assert [r["operation"]["event"]["sequence"] for r in ops] == [1, 2]
        assert [r["product"] for r in ops] == ["mycelium", "monarr"]
        assert ops[0]["actor"] == ops[1]["actor"] and ops[0]["subject"] != ops[1]["subject"]
    terms = ["Orbit Survey", "private-fixture", "operator_proof"]
    terms += [g[k] for g in grants for k in ("client", "profile", "follow_operator")]
    encoded = json.dumps(ops)
    assert str(lab.base) not in encoded and not any(term in encoded for term in terms)
    terms += [str(path) for path in operators]
    terms += [g[k] for g in grants for k in ("id", "actor")]
    for record in ops:
        operation = record["operation"]
        event = operation["event"]
        terms += [record[k] for k in ("grant_digest", "authorization_digest", "confirmation", "subject", "actor")]
        terms += [operation["request_id"], operation["digest"], event["id"]]
        terms += [event["change"]["target"][k] for k in ("id", "revision")]
    assert (lab.data / "monarr.db").is_file()
    assert (lab.base / "mon.log").is_file()
    for file in [lab.base / "mon.log", *lab.base.glob("mon.*.log"), *lab.data.rglob("*")]:
        if file.is_file():
            raw = file.read_bytes()
            assert not any(term.encode() in raw for term in terms)
            assert not any(key in raw for key in keys)
    for file in [*lab.base.glob("owner*.log"), *profile.rglob("*")]:
        if file.is_file():
            raw = file.read_bytes()
            assert not any(key in raw for key in keys)


def verify_follows(lab):
    """Exercise a local subscription through two installations and a separate principal."""
    base = lab.base
    admin, reader, follow = base / "admin", base / "reader", base / "follows"
    profile = lab.directory("owner")
    catalog = profile / "swarm_catalog.db"
    root = lab.directory("pool")
    original = root / "sentinel.mkv"
    original.write_bytes(b"synthetic media" * 1024)
    store = lab.storage("storage", root, writable=True)
    shell, mon, other = base / "shell", base / "mon", base / "other"
    operator, second = base / "operator", base / "second"
    public = lab.cli("mycelium", "--state", operator, "init-operator")["operator"]
    different = lab.cli("mycelium", "--state", second, "init-operator")["operator"]

    def start(enabled=True):
        retain_log(lab, "owner")
        args = ["--socket", admin, "serve", "--profile", profile, "--storage-socket", store,
                "--read-socket", reader]
        if enabled:
            args += ["--follow-socket", follow]
        lab.start("owner", "myceliumd", args, lambda: rpc(admin, "status"))

    def household(enabled=True):
        retain_log(lab, "mon")
        env = {"MONARR_MYCELIUM_READ_SOCKET": str(reader), "MONARR_MYCELIUM_READER": str(mon)}
        if enabled:
            env["MONARR_MYCELIUM_FOLLOW_SOCKET"] = str(follow)
        lab.start("mon", "monarr", ["--config", lab.config, "serve"], lambda: lab.mon("status"), env)

    for bad in (reader, admin, store, root / "forbidden"):
        lab.cli("myceliumd", "--socket", admin, "serve", "--profile", base / "unused",
                "--read-socket", reader, "--storage-socket", store, "--follow-socket", bad, ok=False)
        assert not (base / "unused").exists() and not reader.exists()
    start(False)
    assert not follow.exists()
    denied = rpc(admin, "invite_reader", client=different, product="mycelium", catalog=True,
                 follow_operator=public, ok=False)
    assert denied["error"] == "follow_disabled"
    lab.stop("owner")
    seed(catalog, lab.cli("mycelium_reader_fixture"))
    start()
    assert stat.S_IMODE(follow.stat().st_mode) == 0o600
    rejected_http(follow, b'{"action":"approve_reader"}', path="/control/v1/follows")
    rejected_http(follow, b'{}', path="/control/v1/follows", origin=True)
    for key, catalog_scope in ((public, False), (different, True)):
        denied = rpc(admin, "invite_reader", client=different, product="mycelium", catalog=catalog_scope,
                     follow_operator=key, ok=False)
        assert denied["error"] == "invalid_reader"

    key = operator, public
    sid = pair(lab, admin, shell, catalog=True, operator=key)
    mid = pair(lab, admin, mon, "monarr", catalog=True, operator=key)
    oid = pair(lab, admin, other, catalog=True, operator=(second, different))
    sp, mp, op = operator / f"{sid}.json", operator / f"{mid}.json", second / f"{oid}.json"

    def standalone(*args, pin=sp, state=shell, endpoint=follow, ok=True):
        return lab.cli("mycelium", "--state", state, "--socket", endpoint,
                       "follow", "--operator", pin, *args, ok=ok)

    def relay(*args, ok=True):
        return lab.mon("follow", "--operator", mp, *args, ok=ok)

    def releases():
        return lab.cli("mycelium", "--state", shell, "--socket", reader, "releases", "Orbit")["releases"]

    household(False)
    assert "MONARR_MYCELIUM_FOLLOW_SOCKET" in relay("snapshot", ok=False)
    lab.stop("mon")
    household()
    assert "invalid_request" in standalone("snapshot", endpoint=reader, ok=False)
    assert "operator_denied" in standalone("snapshot", pin=op, ok=False)
    assert "unsafe_reader_state" in standalone("snapshot", pin=mp, ok=False)
    before = lab.health(store)
    baseline = inventory(root)
    with changes(root, original, shell, mon, operator, second, sp, mp, op) as changed:
        initial, mon_initial = standalone("snapshot"), relay("snapshot")
        assert initial == {"kind": "snapshot", "sequence": 0, "follows": [], "cursor": initial["cursor"]}
        assert dict(mon_initial, cursor=initial["cursor"]) == initial
        assert initial["cursor"] != mon_initial["cursor"]
        top, next_row, _ = releases()
        target = {k: top[k] for k in ("id", "revision")}
        preview = ["preview", top["id"], top["revision"]]
        assert "refresh_catalog" in relay(*preview, ok=False)
        assert "refresh_catalog" in standalone("preview", top["id"], next_row["revision"], ok=False)
        assert lab.mon("releases", "Orbit")["releases"][0] == top
        shell_quote, mon_quote = standalone(*preview), relay(*preview)
        for quote in (shell_quote, mon_quote):
            assert quote["kind"] == "preview"
            plan = quote["plan"]
            assert plan["base_sequence"] == plan["payload_bytes"] == plan["credits"] == 0
            assert plan["purpose"] == "private_subscription" and plan["title"] == top["title"]
            assert plan["change"] == {"action": "follow", "target": target}
            assert len(quote["digest"]) == 64 and len(plan["confirmation"]) == 32
        assert shell_quote["plan"]["grant_digest"] != mon_quote["plan"]["grant_digest"]
        args = commit_args(shell_quote)
        request = shell_quote["plan"]["request_id"]
        assert standalone(*preview, "--request", request) == shell_quote
        assert "request_conflict" in standalone(*preview, "--request", request, "--remove", ok=False)
        assert "stale_preview" in relay(*args, ok=False)
        assert "stale_preview" in standalone(*commit_args(shell_quote, digest="e" * 64), ok=False)
        assert "operation_not_found" in standalone("operation", request, ok=False)
        assert standalone("snapshot") == initial and relay("snapshot") == mon_initial
        lose_commit_response(follow, base / "proxy", lambda: standalone(*args, endpoint=base / "proxy", ok=False))
        assert "stale_preview" in relay(*commit_args(mon_quote), ok=False)
        assert "follow_unchanged" in relay(*preview, ok=False)
        stale = standalone("preview", next_row["id"], next_row["revision"])
        lab.stop("owner", crash=True)
        start()
        assert "stale_preview" in standalone(*commit_args(stale), ok=False)
        with ThreadPoolExecutor(max_workers=3) as workers:
            results = list(workers.map(lambda _: standalone(*args), range(3)))
        receipt = standalone("operation", request)
        assert results == [receipt] * 3
        assert set(receipt) == {"kind", "request_id", "digest", "committed_at", "event"}
        assert receipt["kind"] == "operation" and receipt["request_id"] == request
        assert receipt["digest"] == shell_quote["digest"]
        event = receipt["event"]
        assert event == {"id": event["id"], "sequence": 1, "change": shell_quote["plan"]["change"]}
        assert "operation_not_found" in relay("operation", request, ok=False)
        assert "request_conflict" in standalone(*commit_args(shell_quote, digest="c" * 64), ok=False)
        assert "confirmation_used" in standalone(*commit_args(shell_quote, request_id="f" * 32), ok=False)
        assert "snapshot_required" in relay("events", "--after", initial["cursor"], ok=False)
        assert standalone("snapshot")["follows"] == relay("snapshot")["follows"] == [target]
        assert standalone("snapshot", pin=op, state=other)["follows"] == []
        assert not changed(), "a private subscription modified a payload or client file"
    assert lab.health(store) == before and inventory(root) == baseline
    print("PASS  Operator consent, exact previews, lost response, restart and concurrent retries", flush=True)

    # The household can inspect the plan while locked. Never send the commit
    # to the owner until the daemon has rechecked its local mutation gate.
    lab.stop("owner")
    with closing(sqlite3.connect(f"file:{catalog}?mode=rw", uri=True)) as db, db:
        db.execute("UPDATE catalog_releases SET quarantined_state='soft_quarantined' WHERE log_seq=4")
    start()
    assert top not in releases()
    lab.stop("mon")
    config = lab.config.read_text()
    lab.config.write_text(config.replace("[general]", "[general]\nlock_runtime_mutations = true"))
    household()
    remove = relay(*preview, "--remove")
    assert remove["plan"]["title"] is None and remove["plan"]["base_sequence"] == 1
    assert remove["plan"]["change"] == {"action": "unfollow", "target": target}
    assert "mutations are locked" in relay(*commit_args(remove), ok=False)
    assert standalone("snapshot")["follows"] == [target]
    lab.stop("mon")
    lab.config.write_text(config)
    household()
    another = ["preview", next_row["id"], next_row["revision"]]
    pending = standalone(*another)
    lab.stop("storage")
    lab.storage("wrong", lab.directory("other-pool"), endpoint=store)
    assert "storage_pool_changed" in standalone("snapshot", ok=False)
    assert "storage_pool_changed" in relay(*commit_args(remove), ok=False)
    lab.stop("wrong")
    with changes(root, original, shell, mon, operator, sp, mp) as changed:
        assert "storage_unavailable" in standalone(*commit_args(pending), ok=False)
        assert "storage_unavailable" in standalone(*another, ok=False)
        assert standalone("operation", request) == standalone(*args) == receipt
        removal = relay(*commit_args(remove))
        assert removal["event"]["change"] == remove["plan"]["change"]
        assert removal["event"]["sequence"] == 2 and event["id"] != removal["event"]["id"]
        page = standalone("events", "--after", initial["cursor"], "--limit", "1")
        assert page == {"kind": "events", "from": 0, "through": 1, "events": [event],
                        "cursor": page["cursor"], "more": True}
        rest = standalone("events", "--after", page["cursor"])
        assert rest == {"kind": "events", "from": 1, "through": 2, "events": [removal["event"]],
                        "cursor": rest["cursor"], "more": False}
        final = standalone("snapshot")
        assert final == {"kind": "snapshot", "follows": [], "sequence": 2, "cursor": rest["cursor"]}
        assert standalone("events", "--after", rest["cursor"]) == dict(rest, events=[], **{"from": 2})
        mon_events = relay("events", "--after", mon_initial["cursor"])
        assert mon_events["events"] == [event, removal["event"]]
        assert mon_events["cursor"] != rest["cursor"] and mon_events["cursor"] == relay("snapshot")["cursor"]
        assert "snapshot_required" in standalone("events", "--after", mon_events["cursor"], ok=False)
        assert not changed(), "a replay or withdrawal modified a payload or client file"
    print("PASS  Mutation lock, pool replacement, offline removal after withdrawal and scoped event replay", flush=True)

    lab.storage("storage", root, writable=True)
    assert "stale_preview" in standalone(*commit_args(pending), ok=False)
    revoke_quote = standalone(*another)
    lab.stop("storage")
    revoke_during_probe(store, admin, sid, lambda: standalone(*commit_args(revoke_quote), ok=False))
    lab.storage("storage", root, writable=True)
    for denied in (["snapshot"], ["events", "--after", initial["cursor"]], ["operation", request],
                   args, commit_args(revoke_quote)):
        assert "reader_denied" in standalone(*denied, ok=False)
    assert relay("snapshot")["sequence"] == 2
    lab.stop("owner")
    start(False)
    assert not follow.exists() and "owner_unavailable" in relay("snapshot", ok=False)
    assert lab.mon("releases", "Orbit")["count"] == 2
    rpc(admin, "revoke_reader", id=oid)
    lab.stop("owner")
    start()
    assert relay("operation", removal["request_id"]) == removal
    assert "reader_denied" in standalone("snapshot", pin=op, state=other, ok=False)
    assert "reader_denied" in standalone(*args, ok=False)
    assert relay("events", "--after", mon_initial["cursor"]) == mon_events
    assert lab.health(store) == before and inventory(root) == baseline
    assert not (lab.data / "swarm-data").exists()
    lab.stop("mon")
    lab.stop("owner")
    check_stopped_state(lab, profile, [shell, mon, other], [operator, second])
    print("PASS  Revocation, disabled listener, private journal, household isolation and no payload changes", flush=True)
    return dict(retries=len(results), events=len(mon_events["events"]),
                last_sequence=final["sequence"], remaining=len(final["follows"]))
