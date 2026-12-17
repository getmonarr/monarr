"""Detached legacy evidence tests. No client, tracker or daemon database."""
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_legacy_groups as legacy


class LegacyGroups(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.row_factory = sqlite3.Row
        self.db.executescript("""
            CREATE TABLE transfer_resolution_holds(source,row_key);
            CREATE TABLE torrent_attempts(info_hash);
            CREATE TABLE torrent_attempts_v41(info_hash);
            CREATE TABLE transfer_bindings(id,info_hash,catalog_item_id);
            CREATE TABLE catalog_items(id,kind,root_path);
            CREATE TABLE catalog_nodes(id,catalog_item_id,node_kind);
            CREATE TABLE media_files(id,catalog_item_id,path,dev,ino,size_bytes,
                                     superseded,source_info_hash);
            CREATE TABLE media_file_details(media_file_id,node_ids_json);
            INSERT INTO transfer_bindings VALUES('b','abc','show');
            INSERT INTO transfer_resolution_holds VALUES('binding','b'),('slot','abc:0');
            INSERT INTO catalog_items VALUES('show','tv','/data/Library/Show');
            INSERT INTO catalog_nodes VALUES('e','show','episode');
            INSERT INTO media_file_details VALUES('f','["e"]');
        """)
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.src = "/data/Downloads/release.mkv"
        self.dst = "/data/Library/Show/e.mkv"
        self.link = self.root / "Downloads/release.mkv"
        self.video = self.root / "Library/Show/e.mkv"
        self.link.parent.mkdir()
        self.video.parent.mkdir(parents=True)
        self.video.write_bytes(b"sample")
        os.link(self.video, self.link)
        self.s = legacy._stamp(self.root, self.src)
        self.db.execute("INSERT INTO media_files VALUES('f','show',?,?,?,?,0,'abc')",
                        (self.dst, self.s["dev"], self.s["ino"], self.s["size"]))
        self.b = dict(catalog_item_id="show", root_path="/data/Library/Show",
                      kind="tv", node_ids_json='["e"]')
        self.f = dict(binding_id="b", media_file_id="f", catalog_node_id="e",
                      match_source="metainfo_slot", file_index=0, relative_path="release.mkv",
                      dev=self.s["dev"], ino=self.s["ino"], size_bytes=self.s["size"])
        self.previous = dict(records=[self.f.copy()], classification="active_metadata_match")
        self.manifest = dict(complete=True, hash="abc", file_size=self.s["size"],
                             index=0, path=self.src, torrent_size=self.s["size"])
        self.proof = dict(self.s, owner="show", root=self.b["root_path"], mid="f", kind="tv")

    def inspect(self):
        return legacy._slot(self.db.cursor(), "abc", self.b, self.f,
                            [legacy._stamp(self.root, self.src)], self.previous,
                            {"f": {"current": [self.manifest]}}, {self.dst: self.proof},
                            {self.dst: legacy._stamp(self.root, self.dst)}, self.s["size"])

    def test_matching_bytes_do_not_resolve_a_crossed_episode(self):
        self.assertEqual(self.inspect()["issues"], [])
        self.db.execute("""UPDATE media_file_details SET node_ids_json='["other"]'""")
        self.assertIn("episode_conflict", self.inspect()["issues"])
        self.f["catalog_node_id"] = "other"
        with self.assertRaisesRegex(ValueError, "historic slot changed"):
            self.inspect()

    def test_old_size_and_manifest_do_not_cover_a_new_revision(self):
        self.proof["ctime_ns"] -= 1
        self.assertIn("no_matching_checksum", self.inspect()["issues"])
        self.manifest["index"] = 1
        self.assertIn("no_matching_manifest", self.inspect()["issues"])
        self.link.unlink()
        self.link.write_bytes(self.video.read_bytes())
        with self.assertRaisesRegex(ValueError, "download identity"):
            self.inspect()

    def test_additional_links_and_indirect_paths(self):
        os.link(self.video, self.root / "extra")
        self.assertIn("nonexclusive_links", self.inspect()["issues"])
        self.link.unlink()
        self.link.symlink_to(self.video)
        with self.assertRaisesRegex(ValueError, "indirect"):
            self.inspect()

    def test_new_attempt_in_either_table_blocks_the_historical_group(self):
        old, slots = {"abc": {"binding_id": "b"}}, {"abc:0": {}}
        self.assertIn("abc", legacy._ledger(self.db.cursor(), old, slots))
        for table in ("torrent_attempts", "torrent_attempts_v41"):
            self.db.execute(f"INSERT INTO {table} VALUES('ABC')")
            with self.assertRaisesRegex(ValueError, "another attempt"):
                legacy._ledger(self.db.cursor(), old, slots)
            self.db.execute(f"DELETE FROM {table}")
        self.db.execute("DELETE FROM transfer_resolution_holds WHERE source='slot'")
        with self.assertRaisesRegex(ValueError, "different resolution holds"):
            legacy._ledger(self.db.cursor(), old, slots)


if __name__ == "__main__":
    unittest.main()
