"""Exercise the broker's shorter-file guard through live local services on synthetic pools."""
from contextlib import closing, ExitStack
from pathlib import Path
import secrets
import sqlite3
import tempfile

from mycelium_handoff_provider import Providers
from mycelium_handoff_seeds import handoff_seeds
from mycelium_handoff_service import ServiceProfiles
from verify_mycelium_handoff import offer
from verify_mycelium_standalone import BLOCK, Lab, MARKER, inventory, rpc, sha


def check(suite):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    binaries = suite.parent.parent
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="mp-") as work, ExitStack() as cleanup:
        root = Path(work).resolve(strict=True)
        provider = Providers()
        cleanup.callback(provider.close)
        profiles = ServiceProfiles(suite, binaries / "myceliumd", root, provider=provider)
        lab = Lab(root, binaries)
        cleanup.callback(lab.close)
        cleanup.callback(profiles.close)
        return _exercise(lab, profiles)


def _check_protection(store, size, marker):
    # This is the disposable fixture's only open claim. Read the committed
    # state, including the WAL, without opening a second storage writer.
    uri = (store.parent / "payload.db").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.execute("BEGIN")
        assert db.execute("PRAGMA user_version").fetchone() == (4,)
        (pool, generation, seal), = db.execute("SELECT id, generation, protection_seal FROM pool")
        # Verify persistence across retries. Only the broker can authenticate the seal.
        assert isinstance(seal, bytes) and len(seal) == 32
        (length, tag, progress), = db.execute("SELECT size, tag, progress FROM claims")
        assert length == size and progress == BLOCK
        assert list(db.execute("SELECT size, tag FROM protected_files")) == [(size, tag)]
        assert len(generation) == 32 and bytes.fromhex(generation).hex() == generation
        assert len(marker) == 64 and (pool + generation).encode("ascii") == marker
        return tag, seal


def _exercise(lab, profiles):
    # The second block would make the in-progress download a byte-for-byte
    # copy of the second episode. The separate sender holds only the longer file.
    longer = secrets.token_bytes(3 * BLOCK + 37)
    episodes = [secrets.token_bytes(BLOCK + 777), longer[:2 * BLOCK]]
    a, b = [lab.directory(role + "-pool") for role in ("sender", "receiver")]
    for pool, payloads in [(a, [longer]), (b, episodes)]:
        for i, data in enumerate(payloads):
            with (pool / f"{i}.mkv").open("xb") as file:
                file.write(data)
    sa = lab.storage("sender-store", a)
    sb = lab.storage("receiver-store", b, writable=True)
    sender, initial = profiles.start("sender")
    receiver, first = profiles.start("receiver", initial["paired_listen"])

    def adopt(service, store, pool, i, data):
        obj = lab.cli("monarr-storaged", "--socket", store, "adopt", f"fixture:{i}", pool / f"{i}.mkv")
        return rpc(service, "bind", object_id=obj["object_id"], sha256=sha(data))["binding"]

    source = adopt(sender, sa, a, 0, longer)
    bindings = [adopt(receiver, sb, b, i, data) for i, data in enumerate(episodes)]
    item, = offer(sender, [source])
    original = inventory(b)
    part = rpc(receiver, "receive", max_blocks=1, **item)
    assert not part["complete"] and part["offset"] == part["received_bytes"] == BLOCK
    # A direct receive protects its signed identity before the first block.
    # Pin that exact generation and claim before any replay or preview.
    marker = (b / MARKER).read_bytes()
    protected = _check_protection(sb, len(longer), marker)

    def unchanged_protection():
        assert (b / MARKER).read_bytes() == marker
        assert _check_protection(sb, len(longer), marker) == protected

    path, = set(inventory(b)) - set(original)
    assert path.read_bytes() == longer[:BLOCK] and path.stat().st_nlink == 1
    baseline = rpc(receiver, "transfers")["transfers"]
    pending, = [r for r in baseline if r["state"] != "verified"]
    assert pending["id"] == part["id"] and pending["offset"] == BLOCK and pending["state"] == "receiving"

    with handoff_seeds(lab, sb, b, bindings, episodes, partial=(path, longer[:BLOCK])) as (bt, observe, tracking):
        health = lab.health(sb)
        assert health["objects"] == 2 and health["writers"] == 0
        assert marker[:32] == health["pool_id"].encode("ascii")

        def checkpoint(name):
            unchanged_protection()
            assert lab.health(sb) == health
            assert rpc(receiver, "transfers")["transfers"] == baseline
            assert rpc(receiver, "status")["binding_count"] == 2
            observe(name)

        checkpoint("before")
        assert rpc(receiver, "receive", ok=False, **item)["error"] == "storage_content_conflict"
        checkpoint("direct_refusal")
        profiles.stop("receiver", crash=True)
        unchanged_protection()
        observe("receiver_offline")
        receiver, second = profiles.start("receiver", initial["paired_listen"])
        assert second["profile_id"] == first["profile_id"]
        checkpoint("receiver_restart")
        env = dict(MONARR_STORAGE_SOCKET=str(sb), MONARR_BT_SOCKET=str(bt),
                   MONARR_MYCELIUM_SOCKET=str(receiver), MONARR_MYCELIUM_PROFILE_ID=first["profile_id"],
                   MONARR_MYCELIUM_TLS_PEER_SHA256=profiles.pins["sender"])
        try:
            status = lab.start("mon", "monarr", ["--config", lab.config, "serve"], lambda: lab.mon("status"), env)
            assert status["ready"] and status["shared_pool"] and status["monarrbt_ready"]
            assert status["mycelium_ready"] and not status["embedded_swarm"] and not status["mutations_locked"]
            for args in [("receive", item["id"], "--sha256", item["sha256"]),
                         ("season", "--file", item["id"] + ":" + item["sha256"])]:
                plan = lab.mon(*args)
                assert plan["preview"] and plan["received_bytes"] == 0
                assert plan["remaining_bytes"] == len(longer) - BLOCK
                assert plan["files"][0]["state"] == "resumable"
                checkpoint("preview_" + args[0])
                error = lab.mon(*args, "--execute", ok=False)
                assert "transfer held to prevent a duplicate" in error
                assert lab.mon("transfers")["transfers"] == baseline
                checkpoint("monarr_" + args[0])
                if args[0] == "season":
                    error = lab.mon(*args, "--execute", ok=False)
                    assert "transfer held to prevent a duplicate" in error
                    checkpoint("season_replay")
        finally:
            if "mon" in lab.active:
                lab.stop("mon")
    unchanged_protection()
    tracking["protected_generation_verified"] = True
    tracking["unchanged_v4_seal"] = True
    assert len(inventory(a)) == 1 and (a / "0.mkv").read_bytes() == longer
    return dict(synthetic=True, loopback=True, shared_pool=True, original_bytes=len(episodes[1]),
                proposed_bytes=len(longer), held_at_bytes=BLOCK, preview_download_bytes=0,
                refused=["mycelium_receive", "monarr_receive", "monarr_season"],
                receiver_reauthenticated=True, unchanged_partial=True, tracking=tracking)
