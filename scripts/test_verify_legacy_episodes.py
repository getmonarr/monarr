"""Check the independent episode, alias and supersession witnesses offline."""

import sqlite3
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_legacy_episodes import plan


class EpisodeReview(unittest.TestCase):
    def setUp(self):
        db = self.db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.executescript("""
            CREATE TABLE transfer_bindings(id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                release_title, state, hnr_protected, blocklisted, attempt_id);
            CREATE TABLE transfer_file_bindings(binding_id, info_hash, file_index, relative_path,
                catalog_item_id, catalog_node_id, media_file_id, dev, ino, size_bytes, match_source, imported_at);
            CREATE TABLE transfer_resolution_holds(source, row_key);
            CREATE TABLE torrent_attempts(info_hash);
            CREATE TABLE torrent_attempts_v41(info_hash);
            CREATE TABLE grab_history(info_hash, catalog_item_id, node_id, indexer_id, release_title, outcome);
            CREATE TABLE tracker_snatches(info_hash, release_title, satisfied);
            CREATE TABLE catalog_nodes(id, catalog_item_id, node_kind, index_number, secondary_index, parent_node_id);
            CREATE TABLE catalog_items(id, kind, root_path);
            CREATE TABLE media_files(id, path, catalog_item_id, dev, ino, size_bytes,
                source_info_hash, superseded, imported_at);
            CREATE TABLE media_file_details(media_file_id, node_ids_json);
            CREATE TABLE inode_index(path, dev, ino, size_bytes, source_transfer_hash, nlink);
            INSERT INTO catalog_items VALUES('show','tv','/data/Library/Show');
            INSERT INTO catalog_nodes VALUES('s2','show','season',2,NULL,NULL),('s3','show','season',3,NULL,NULL),
                ('ep','show','episode',2,3,'s2'),('other','show','episode',3,2,'s3');
        """)
        name = "Series.S02E03.mkv"
        for i, role in enumerate(("old", "pack", "alternate"), 1):
            h = str(i) * 40
            db.execute("""INSERT INTO transfer_bindings VALUES(?,?,'show','["ep"]','index',?,
                       'seeding',1,0,'')""", (role, h, role))
            db.execute("INSERT INTO transfer_resolution_holds VALUES('binding',?)", (role,))
            db.execute("INSERT INTO grab_history VALUES(?,'show','ep','index',?,'snatched')", (h, role))
            db.execute("INSERT INTO tracker_snatches VALUES(?,?,0)", (h, role))
            db.execute("INSERT INTO inode_index VALUES(?,4,?,100,?,?)",
                       (f"/data/Downloads/{role}/{name}", i, h, 1 if i == 3 else 2))
            if role != "alternate":
                path = f"/data/Library/Show/{role}/{name}"
                db.execute("INSERT INTO inode_index VALUES(?,4,?,100,?,2)", (path, i, h))
                db.execute("INSERT INTO media_files VALUES(?,?,'show',4,?,100,?,?,?)",
                           (role, path, i, h, int(role == "old"), f"2026-01-0{i}T00:00:00Z"))
                db.execute("""INSERT INTO media_file_details VALUES(?,'["ep"]')""", (role,))
            if role != "old":
                db.execute("""INSERT INTO transfer_file_bindings VALUES(?,?,0,?,'show',?,
                           'pack',4,?,100,'metainfo_slot','now')""",
                           (role, h, name, None if role == "pack" else "ep", i))
                db.execute("INSERT INTO transfer_resolution_holds VALUES('slot',?)", (h + ":0",))
        db.executescript("""
            CREATE TABLE transfer_file_bindings_v41 AS SELECT * FROM transfer_file_bindings;
            CREATE TABLE transfer_bindings_v41 AS SELECT * FROM transfer_bindings;
        """)

    def test_proposes_paired_metadata_only_and_preserves_stale_download(self):
        self.db.execute("PRAGMA query_only=ON")
        p = plan(self.db)
        self.assertIsNone(self.db.row_factory)
        self.db.row_factory = sqlite3.Row
        self.assertEqual(plan(self.db), p)
        self.assertIs(self.db.row_factory, sqlite3.Row)
        pack, alternate = p["corrections"]
        self.assertEqual((pack["new_node_id"], pack["new_media_file_id"]), ("ep", "pack"))
        self.assertEqual((alternate["new_node_id"], alternate["new_media_file_id"]), ("ep", None))
        self.assertEqual(alternate["evidence"]["slot_identity"], [4, 3, 100])
        old, = p["superseded"]
        self.assertEqual((old["media_file_id"], old["replacement_media_file_id"]), ("old", "pack"))

    def test_requires_exact_transposed_old_coordinates(self):
        for table in ("transfer_file_bindings", "transfer_file_bindings_v41"):
            self.db.execute(f"DELETE FROM {table} WHERE binding_id='alternate'")
            self.db.execute(f"UPDATE {table} SET catalog_node_id='other'")
        slot, = plan(self.db)["corrections"]
        self.assertEqual((slot["kind"], slot["old_node_id"], slot["new_node_id"]), ("transpose", "other", "ep"))
        self.db.execute("UPDATE catalog_nodes SET secondary_index=4 WHERE id='other'")
        with self.assertRaises(ValueError):
            plan(self.db)

    def test_fails_closed_on_conflicts_and_missing_witnesses(self):
        for change in (
            "UPDATE transfer_file_bindings SET file_index=3 WHERE binding_id='pack'",
            "UPDATE transfer_bindings SET attempt_id='new' WHERE id='old'",
            "UPDATE tracker_snatches SET satisfied=1 WHERE release_title='old'",
            "UPDATE media_files SET imported_at='2027-01-01' WHERE id='old'",
            "UPDATE media_files SET imported_at='2027-01-01T00:00:00Z' WHERE id='old'",
            "UPDATE inode_index SET nlink=3 WHERE ino=2",
            "INSERT INTO torrent_attempts SELECT info_hash FROM transfer_bindings WHERE id='pack'",
            "INSERT INTO catalog_nodes VALUES('dup','show','episode',2,3,'s2')",
            "DELETE FROM transfer_resolution_holds WHERE source='slot' AND row_key LIKE '2%'",
            "DELETE FROM media_files WHERE id='pack'",
        ):
            with self.subTest(change=change):
                self.db.execute("SAVEPOINT trial")
                self.db.execute(change)
                with self.assertRaises(ValueError):
                    plan(self.db)
                self.db.execute("ROLLBACK TO trial")
                self.db.execute("RELEASE trial")


if __name__ == "__main__":
    unittest.main()
