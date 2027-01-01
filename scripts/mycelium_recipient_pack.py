"""Verify C's own season tracker against a pack supplied by the renewed relay."""
import hashlib
import json

from mycelium_service_pool import _Route
from verify_mycelium_standalone import BLOCK, bencode, changes, inventory, rpc, sha
from verify_mycelium_storage_startup import eventually


class RecipientPack:
    """Only synthetic loopback jobs and generated metainfo. Never assemble a file."""

    def __init__(self, stack, lab, holder, destination, episodes):
        self.stack, self.lab = stack, lab
        self.store = destination
        self.pool = lab.base / "recipient-pool"
        self.rows = []
        self.root = lab.directory("cb")
        self.socket = self.root / "b"
        self.episodes = episodes
        data = b"".join(episodes)
        # A second independent tracker uses different paths and the same v1
        # piece boundaries. At least two pieces cross episode boundaries.
        assert len(episodes) == 3 and all(sum(map(len, episodes[:i])) % BLOCK for i in (1, 2))
        info = {"private": 1, "name": "Received", "piece length": BLOCK,
                "pieces": b"".join(hashlib.sha1(data[i:i+BLOCK]).digest()
                                    for i in range(0, len(data), BLOCK)),
                "files": [{"length": len(item), "path": [f"S01E{i:02}.mkv"]}
                          for i, item in enumerate(episodes, 1)]}
        self.route = _Route(stack, "c", hashlib.sha1(bencode(info)).digest(), False, block_data=data)
        self.meta = self.root / "season.torrent"
        with self.meta.open("xb") as out:
            out.write(bencode({"announce": self.route.origin + "/announce", "info": info}))
        self.pin = sha(self.meta.read_bytes())
        proof = lab.cli("monarrbt", "--socket", holder, "pack-proof", "a")
        assert proof["file_count"] == 3 and proof["ok"]
        self.proof = proof["source_proof"]
        assert len(self.proof) == 64
        args = ["serve", "--state", self.root, "--socket", self.socket,
                "--storage", destination, "--allow-loopback-fixtures",
                "--allow-tracker", self.route.origin]
        status = lab.start("recipient-bt", "monarrbt", args, lambda: rpc(self.socket, "status"))
        assert status["storage_pool_id"] == lab.health(destination)["pool_id"]
        assert status["storage_pool_id"] != rpc(holder, "status")["storage_pool_id"]
        self.idle()

    def idle(self, *, registered=False):
        status = rpc(self.socket, "status")
        assert not self.route.errors and not self.route.events
        assert not status["sessions"] and not status["network_announces"]
        assert [j["job"] for j in status["jobs"]] == (["c"] if registered else [])

    def args(self, files, *, execute):
        assert files[0] == "season"
        args = ["season-pack", *files[1:], "--metainfo", self.meta, "--job", "c",
                "--source-proof", self.proof]
        if execute:
            args.extend(["--torrent-sha256", self.pin])
        return args

    def start(self, offers, max_blocks):
        """Preflight against the relay, deny a mismatched proof and start with a transfer limit."""
        files = ["season"]
        for row in offers:
            files.extend(["--file", row["id"] + ":" + row["sha256"]])
        query = self.args(files, execute=False)
        assert not inventory(self.pool)
        before = self.lab.health(self.store)
        with changes(self.pool) as changed:
            wrong = [*query[:-1], ("0" if self.proof[0] != "0" else "1") + self.proof[1:]]
            denied = self.lab.mon(*wrong)
            assert denied["preview"] and not denied["pack"]["compatible"]
            assert denied["pack"]["check"] == "source_proof_mismatch"
            self.lab.mon(*wrong, "--execute", "--torrent-sha256", self.pin, ok=False)
            plan = self.lab.mon(*query)
            self.check(plan, execute=False, replay=False)
            assert plan["preview"] and plan["remaining_bytes"] == sum(map(len, self.episodes))
            assert not changed() and self.lab.health(self.store) == before
        started = self.lab.mon(*self.args(files, execute=True), "--execute",
                               "--max-blocks", str(max_blocks))
        assert not started["complete"] and not started["preview"]
        self.check(started, execute=True, replay=False)
        return started

    def check(self, response, *, execute, replay):
        pack = response["pack"]
        assert pack["job"] == "c" and pack["torrent_sha256"] == self.pin
        assert pack["compatible"] and pack["check"] == "source_proof_matched"
        assert self.proof not in json.dumps(response) and self.route.origin not in json.dumps(response)
        complete = execute and response["complete"]
        assert pack["registered"] is complete and pack["verified"] is complete
        self.idle(registered=complete)
        if execute:
            states = [r["state"] for r in response["progress"]]
            remaining = sum(r["remaining_bytes"] for r in response["progress"])
            assert remaining == response["remaining_bytes"]
            assert states == (["bound"] * 3 if complete else ["bound", "bound", "resumable"])
            counters = {k: response[k] for k in ("reusable_bytes", "received_bytes",
                                                 "reconciled_bytes", "remaining_bytes")}
            assert sum(counters.values()) == response["total_bytes"] == sum(map(len, self.episodes))
            assert counters["reconciled_bytes"] == 0
            self.rows.append(counters)
        if complete:
            assert pack["replayed"] is replay
            assert self.lab.cli("monarrbt", "--socket", self.socket,
                                "pack-proof", "c")["source_proof"] == self.proof

    def serve(self):
        """Explicitly seed the registered job. Check every block and both tracker counters."""
        self.idle(registered=True)
        before = inventory(self.pool)
        assert len(before) == len(set(before.values())) == 3
        assert all(p.stat().st_nlink == 1 for p in before)
        total = sum(map(len, self.episodes))
        count = (total + BLOCK - 1) // BLOCK
        with changes(self.pool, *before) as touched:
            self.route.seed(self.stack, self.socket)
            for i in range(1, count):
                self.route.read(i)
            assert self.route.uploaded == total
            eventually(lambda: self.route.events[-1] == (b"", total))
            report = self.route.finish(self.socket)
            assert self.route.events[0] == (b"started", 0) and report["periodic"] > 0
            assert not rpc(self.socket, "status")["network_announces"]
            assert not touched() and inventory(self.pool) == before
        assert len(self.rows) == 3
        assert sum(row["received_bytes"] for row in self.rows) == total
        return dict(report, accounting=self.rows, blocks_verified=count, full_seed=True, tracker_downloaded=0, bytes_left=0,
                    wrong_proof_held=True, partial_registration=False, implicit_announces=0,
                    tracker_completed_events=0, replay_bytes=0, unchanged_inodes=True,
                    separate_pool_from_relay=True, physical_files=len(before), payload_writes_while_seeding=0)

    def detach(self, receipts):
        before = inventory(self.pool)
        health = self.lab.health(self.store)
        assert len(before) == health["objects"] == 3 and health["bindings"] == 6
        with changes(self.pool, *before) as touched:
            rpc(self.socket, "detach", job="c")
            assert self.lab.health(self.store) == dict(health, bindings=3)
            status = rpc(self.socket, "status")
            assert not status["jobs"] and not status["sessions"] and not status["network_announces"]
            listed = self.lab.mon("bindings")["bindings"]
            assert len(listed) == 3 and all(row in listed for row in receipts)
            assert not touched() and inventory(self.pool) == before
        return dict(binding_counts=[3, 6, 3], tracker_detached=True,
                    receipts_unchanged=True, payload_preserved_on_detach=True)
