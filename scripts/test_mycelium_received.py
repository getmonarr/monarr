"""Negative checks for a received episode, its payment and its storage journal."""
from copy import deepcopy
from hashlib import sha256
from pathlib import Path
import sqlite3
import tempfile
import unittest

from mycelium_prefix_check import _check_protection
from mycelium_received_rewards import ReceivedSeason
from verify_mycelium_standalone import BLOCK, inventory


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        root = Path(work.name).resolve()
        pair = ReceivedSeason.__new__(ReceivedSeason)
        self.pair = pair
        pair.root, pair.member, pair.pool = root, root / "member", root / "sender"
        pair.pool.mkdir()
        (pair.member / "profile/seeds").mkdir(parents=True)
        pair.legacy_changed = lambda: False
        pair.original, pair.result, pair.publication = {}, {}, {}
        for name in ("published.json", "published.torrent"):
            path = pair.member / name
            path.write_bytes(name.encode())
            path.chmod(0o600)
            pair.publication[name] = sha256(path.read_bytes()).digest()
        pool = root / "service/pool"
        pool.mkdir(parents=True)
        pair.bindings = []
        for i in range(3):
            data = bytes([i]) * (i + 1)
            (pool / f"mycelium-{i}.bin").write_bytes(data)
            pair.bindings.append(dict(id=str(i), size=len(data), sha256=sha256(data).hexdigest(),
                                      pieces_root=f"pieces{i}"))
        pair.middle = inventory(pool)
        self.source = pool / "mycelium-1.bin"
        pair.publisher = dict(access=dict(payload=dict(member_id="A")))
        actor = dict(member_id="B", member_key="B-key", profile_id="B-profile", lease_id="original",
                     scopes=["receive", "reward"])
        pair.grant = dict(access=dict(payload=actor), membership={"id": "B"}, issuer_key="issuer", swarm_id="here")
        self.access = deepcopy(pair.grant)
        self.access["access"]["payload"]["scopes"] = ["reward"]
        self.award = dict(profile_id="B-profile", lease_id="original",
                          grant=dict(swarm_id="here", member_id="B", member_key="B-key",
                                     edition_id=pair.bindings[1]["sha256"], pieces_root="pieces1", size_bytes=2))

    def verify(self, *, award=None, access=None, source=None):
        calls = []
        result = self.pair.audit(award or self.award, access or self.access, source or self.source, calls.append)
        self.assertEqual(calls, ["received_episode_settled"])
        self.assertEqual(result["measured_episode"], 2)

    def test_exact_episode(self):
        self.verify()
        with self.assertRaises(AssertionError):
            self.verify(source=self.source.with_name("mycelium-0.bin"))

    def test_reject_switched_identity_at_acceptance(self):
        for field in ("member_id", "member_key", "lease_id", "profile_id"):
            access = deepcopy(self.access)
            access["access"]["payload"][field] = "changed"
            with self.subTest(field=field), self.assertRaises(AssertionError):
                self.verify(access=access)
        for field in ("issuer_key", "membership", "swarm_id"):
            with self.subTest(field=field), self.assertRaises(AssertionError):
                self.verify(access={**self.access, field: "another"})

    def test_reject_credit_for_publisher_or_another_episode(self):
        for field, value in (("member_id", "A"), ("member_key", "A-key"), ("edition_id", "different"),
                             ("pieces_root", "pieces0"), ("size_bytes", 1), ("swarm_id", "elsewhere")):
            award = deepcopy(self.award)
            award["grant"][field] = value
            with self.subTest(field=field), self.assertRaises(AssertionError):
                self.verify(award=award)

    def test_reject_changed_release(self):
        (self.pair.member / "published.json").write_bytes(b"edited")
        with self.assertRaises(AssertionError):
            self.verify()


class ProtectionTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.socket = Path(work.name).resolve() / "s"
        self.db = sqlite3.connect(self.socket.parent / "payload.db")
        self.addCleanup(self.db.close)
        self.db.executescript("""
            PRAGMA journal_mode=WAL;
            PRAGMA user_version=4;
            CREATE TABLE pool(id, generation, protection_seal);
            CREATE TABLE protected_files(size, tag);
            CREATE TABLE claims(size, tag, progress);
        """)
        with self.db:
            self.db.execute("INSERT INTO pool VALUES (?,?,zeroblob(32))", ("a" * 32, "b" * 32))
            self.db.execute("INSERT INTO claims VALUES (?,?,?)", (BLOCK * 3, "tag", BLOCK))
            self.db.execute("INSERT INTO protected_files SELECT size, tag FROM claims")
        self.marker = b"a" * 32 + b"b" * 32

    def check(self):
        return _check_protection(self.socket, 3 * BLOCK, self.marker)

    def test_direct_partial_already_protected(self):
        self.assertEqual(self.check(), ("tag", bytes(32)))

    def test_reject_changed_protection(self):
        for sql in ("PRAGMA user_version=2", "PRAGMA user_version=3",
                    "UPDATE pool SET protection_seal=NULL", "UPDATE pool SET protection_seal=zeroblob(31)", "UPDATE pool SET generation='cccccccccccccccccccccccccccccccc'",
                    "UPDATE claims SET progress=0", "UPDATE protected_files SET tag='another'",
                    "UPDATE pool SET generation='broken'", "DELETE FROM protected_files",
                    "INSERT INTO protected_files VALUES (1,'extra')"):
            with self.subTest(sql=sql):
                self.db.execute(sql)
                self.db.commit()
                with self.assertRaises(AssertionError):
                    self.check()
                self.db.executescript(f"""
                    PRAGMA user_version=4;
                    DELETE FROM protected_files;
                    UPDATE claims SET progress={BLOCK};
                    INSERT INTO protected_files SELECT size, tag FROM claims;
                    UPDATE pool SET generation='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', protection_seal=zeroblob(32);
                """)
                self.assertEqual(self.check(), ("tag", bytes(32)))


if __name__ == "__main__":
    unittest.main()
