"""Only compare separately trusted v3 snapshots, never approve or change a pool."""
import os
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from .audit_mycelium_protections import compare
else:
    from audit_mycelium_protections import compare


class ProtectionAudit(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.db, self.trusted = self.root / "journal.db", self.root / "prior.db"
        self.conn = sqlite3.connect(self.db)
        self.addCleanup(self.conn.close)
        self.db.chmod(0o600)
        self.conn.executescript("""
            PRAGMA journal_mode=WAL;
            PRAGMA user_version=3;
            CREATE TABLE pool(id,dev,ino,fingerprint,generation);
            CREATE TABLE protected_files(size,tag);
        """)
        with self.conn:
            self.conn.execute("INSERT INTO pool VALUES (?,?,?,?,?)", ("a"*32, "123", "456", bytes(32), "b"*32))
            self.conn.executemany("INSERT INTO protected_files VALUES (?,?)", [(6, "e"*64), (9, "f"*64)])
        backup = sqlite3.connect(self.trusted)
        try:
            self.conn.backup(backup)
        finally:
            backup.close()
        self.trusted.chmod(0o600)

    def test_match_is_read_only_and_reports_no_identifiers(self):
        before = self.trusted.read_bytes()
        self.assertEqual(compare(self.db, self.trusted, "a"*32), dict(
            journal_version=3, same_enrollment_and_generation=True,
            matching_protected_rows=2, upgrade_executed=False))
        self.assertEqual(before, self.trusted.read_bytes())
        self.assertEqual(self.conn.execute("PRAGMA user_version").fetchone(), (3,))

    def test_reject_self_hardlink_and_unfinished_snapshot(self):
        alias = self.root / "alias"
        os.link(self.db, alias)
        for source in (self.db, alias):
            with self.assertRaises(ValueError):
                compare(self.db, source, "a"*32)
        alias.unlink()
        Path(str(self.trusted) + "-wal").touch()
        with self.assertRaises(ValueError):
            compare(self.db, self.trusted, "a"*32)

    def test_rejects_wrong_pool_even_if_journals_match(self):
        with self.assertRaises(ValueError):
            compare(self.db, self.trusted, "c"*32)

    def test_rejects_alias_hiding_live_wal(self):
        alias = self.root / "other.db"
        self.conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        os.link(self.db, alias)
        with self.conn:
            self.conn.execute("DELETE FROM protected_files WHERE size=9")
        with self.assertRaises(ValueError):
            compare(alias, self.trusted, "a"*32)

    def test_rejects_commit_while_reading_records(self):
        original = compare.__globals__["_inspect"]

        def inspect(conn):
            result = original(conn)
            if conn.execute("PRAGMA database_list").fetchone()[2] == str(self.db):
                with self.conn:
                    self.conn.execute("DELETE FROM protected_files WHERE size=9")
            return result

        with patch(compare.__module__ + "._inspect", side_effect=inspect):
            with self.assertRaisesRegex(ValueError, "committed"):
                compare(self.db, self.trusted, "a"*32)

    def test_current_wal_changes_are_never_ignored(self):
        for sql in ("DELETE FROM protected_files WHERE size=9", "UPDATE protected_files SET size=42",
                    "INSERT INTO protected_files SELECT * FROM protected_files LIMIT 1",
                    "UPDATE pool SET generation='0123456789abcdef0123456789abcdef'",
                    "UPDATE pool SET fingerprint=randomblob(32)", "UPDATE pool SET ino='987'",
                    "PRAGMA user_version=4", "ALTER TABLE pool ADD COLUMN protection_seal BLOB"):
            with self.subTest(sql=sql):
                with self.conn:
                    self.conn.execute(sql)
                with self.assertRaises(ValueError):
                    compare(self.db, self.trusted, "a"*32)
                prior = sqlite3.connect(self.trusted.as_uri()+"?mode=ro&immutable=1", uri=True)
                try:
                    prior.backup(self.conn)
                finally:
                    prior.close()


if __name__ == "__main__":
    unittest.main()
