"""Resume C's interrupted Mycelium season through the running Monarr service."""
from contextlib import contextmanager
import os
import re


class _Recipient:
    def __init__(self, lab, profiles, store, pack):
        self.lab, self.profiles, self.store = lab, profiles, store
        self.pack = pack
        self.signer = profiles.grants["recipient"]["access"]["payload"]["profile_id"]
        self.expected = profiles.pools["recipient"]
        self.offers = self.plan = self.finished = self.replay = None
        self.refused = False

    def _check(self):
        status = self.lab.mon("status")
        assert status["service"] == "monarr" and status["ready"] and not status["embedded_swarm"]
        assert status["storage_ready"] and status["mycelium_ready"] and status["shared_pool"]
        assert status["monarrbt_ready"] is (self.pack is not None)
        assert not status["mutations_locked"]
        # B's independently authorized tracker sessions belong to a different
        # pool. C has its own broker and only accepts this signed B -> C route.
        source = self.profiles._status("relay")
        target = self.profiles._status("recipient")
        assert source["tls_certificate_sha256"] == target["tls_peer_sha256"]
        assert source["tls_peer_sha256"] == target["tls_certificate_sha256"]
        assert target["profile_id"] == self.signer and target["local_receive_authorized"]
        assert source["local_export_authorized"] and source["storage_pool_id"] != self.expected
        health = self.lab.health(self.store)
        assert health["pool_id"] == target["storage_pool_id"] == self.expected
        assert health["allow_writes"] and not health.get("write_hold")
        return health

    def season(self, offers, *, execute, ok=True):
        requested = [(item["id"], item["sha256"]) for item in offers]
        assert len(requested) == 3 and len(set(requested)) == len(requested)
        args = ["season"]
        for export, digest in requested:
            assert re.fullmatch("[0-9a-f]{32}", export) and re.fullmatch("[0-9a-f]{64}", digest)
            args.extend(["--file", f"{export}:{digest}"])
        if self.pack is not None:
            args = self.pack.args(args, execute=execute)
        if execute:
            assert requested == self.offers
            args.append("--execute")
        else:
            assert ok and self.plan is None
        before = self._check()
        if not ok:
            assert execute and self.replay is not None
            error = self.lab.mon(*args, ok=False)
            assert "no authorized source available from the paired peer" in error
            assert self._check() == before
            self.refused = True
            return

        if not execute:
            prior = self.lab.mon("transfers")["transfers"]
            pending, = [item for item in prior if item["state"] != "verified"]
            assert pending["state"] == "receiving" and pending["received"] and pending["offset"] > 0
        answer = self.lab.mon(*args)
        if self.pack is not None:
            self.pack.check(answer, execute=execute, replay=self.finished is not None)
        assert answer["ok"] and answer["preview"] is (not execute) and answer["storage_writable"]
        assert [(row["id"], row["sha256"]) for row in answer["files"]] == requested
        if not execute:
            assert answer["received_bytes"] == 0 and not answer["bindings"]
            assert [row["state"] for row in answer["files"]] == ["bound", "bound", "resumable"]
            assert answer["remaining_bytes"] == pending["size"] - pending["offset"] > 0
            assert self.lab.mon("transfers")["transfers"] == prior and self._check() == before
            self.offers, self.plan, self.pending_id = requested, answer, pending["id"]
        else:
            assert answer["complete"] and answer["remaining_bytes"] == 0
            assert [b["sha256"] for b in answer["bindings"]] == [digest for _, digest in requested]
            assert answer["bindings"][-1]["id"] == self.pending_id
            if self.finished is None:
                assert answer["received_bytes"] == self.plan["remaining_bytes"]
                self.finished = answer
            else:
                assert self.replay is None and answer["received_bytes"] == 0
                assert answer["bindings"] == self.expected_receipts()
                assert self._check() == before
                self.replay = answer
        return answer

    def expected_receipts(self):
        rows = self.finished["bindings"]
        if self.pack is None:
            return rows
        # The initial execution returns the signed Mycelium receipts before
        # MonarrBT's registration. Only the live reader count may change.
        assert len(rows) == 3 and all(row["bindings"] == 1 for row in rows)
        return [dict(row, bindings=2) for row in rows]

    def report(self, *, expected_objects=4):
        assert self.replay is not None and self.refused
        health = self._check()
        assert health["writers"] == 0 and health["objects"] == expected_objects
        # Monarr verifies the recipient's signature on every listed binding.
        receipts = self.lab.mon("bindings")["bindings"]
        assert len(receipts) == len({row["object_id"] for row in receipts}) == expected_objects
        assert all(row["verified"] and row["public_key"] == self.signer for row in receipts)
        assert all(binding in receipts for binding in self.expected_receipts())
        if self.pack is not None:
            assert health["bindings"] == 2 * expected_objects
        return dict(shared_pool=True, paired_member=True, profile_pinned=True, peer_pinned=True,
                    embedded_swarm=False, verified_bindings=len(receipts), partial_id_preserved=True,
                    preview_bytes=self.plan["received_bytes"], remaining_bytes=self.plan["remaining_bytes"],
                    resumed_bytes=self.finished["received_bytes"], replay_bytes=self.replay["received_bytes"],
                    revoked_grant_refused=self.refused)


@contextmanager
def recipient_monarr(lab, profiles, sc, recipient, *, pack=None):
    """Keep the CLI attached to a private, preconfigured C household only."""
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    root = profiles.root
    assert root == lab.base == root.resolve(strict=True) and "mon" not in lab.active
    assert sc == root / "recipient-store/s" and recipient == root / "recipient/m"
    assert lab.config == root / "monarr.toml" and lab.config.resolve(strict=True) == lab.config
    for path in (root, lab.config, sc, recipient):
        meta = path.lstat()
        assert meta.st_uid == os.getuid() and not meta.st_mode & 0o077
    assert sc.is_socket() and recipient.is_socket()
    client = _Recipient(lab, profiles, sc, pack)
    env = dict(MONARR_STORAGE_SOCKET=str(sc), MONARR_MYCELIUM_SOCKET=str(recipient),
               MONARR_MYCELIUM_PROFILE_ID=client.signer,
               MONARR_MYCELIUM_TLS_PEER_SHA256=profiles.pins["relay"])
    if pack is not None:
        assert pack.store == sc and pack.socket == root / "cb/b" and pack.socket.is_socket()
        env["MONARR_BT_SOCKET"] = str(pack.socket)
    try:
        lab.start("mon", "monarr", ["--config", lab.config, "serve"], lambda: lab.mon("status"), env)
        yield client
    finally:
        if "mon" in lab.active:
            lab.stop("mon")
