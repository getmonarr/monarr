"""Check exact file, catalog and audit binding without network access."""
import hashlib
import sqlite3
import struct
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verified_backfill as b


class BackfillTests(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.executescript("""
          create table catalog_items(id, root_path, kind);
          create table media_files(id, catalog_item_id, path, dev, ino, size_bytes, superseded);
          create table media_file_revisions(media_file_id, sha256, stat_token);
          insert into catalog_items values('owner','/data/Library/Show','tv');
          insert into media_files values('a','owner','/data/Library/Show/a.mkv',5,9,10,0);
        """)
        self.path = "/data/Library/Show/a.mkv"
        key = hashlib.sha256(b"".join(s.encode()+bytes(1) for s in (
            "a", "owner", "/data/Library/Show", self.path, "5:9:10"))).digest()
        self.audit = struct.pack(">32sqq32s", key, 1000000001, 2, b"x"*32)
        self.pin = b.fingerprint(self.audit)

    def test_requires_same_catalog_owner_and_revision(self):
        with patch.object(b, "current", return_value=True):
            proofs, exc = b.inventory(self.db, self.audit, self.pin)
            self.assertEqual(list(proofs), [self.path])
            self.assertEqual(exc, {})
            self.db.execute("insert into media_file_revisions values ('a', ?, '5:9:10:1:1:0:2')", (b"z"*32,))
            self.assertEqual(b.inventory(self.db, self.audit, self.pin),
                             ({}, {self.path: "native_conflict"}))
            self.db.execute("update catalog_items set root_path='/data/Library'")
            accepted, held = b.inventory(self.db, self.audit, self.pin)
            self.assertFalse(accepted)
            self.assertEqual(list(held.values()), ["catalog_changed"])

    def test_never_infers_proof_for_a_changed_file_or_index(self):
        with patch.object(b, "current", return_value=False):
            self.assertEqual(b.inventory(self.db, self.audit, self.pin),
                             ({}, {self.path: "changed_or_unavailable"}))
        with self.assertRaisesRegex(RuntimeError, "wrong audit"):
            b.inventory(self.db, self.audit[:-1] + b"z", self.pin)
        with self.assertRaisesRegex(RuntimeError, "duplicate entry"):
            b.inventory(self.db, self.audit*2, b.fingerprint(self.audit*2))


if __name__ == "__main__":
    unittest.main()
