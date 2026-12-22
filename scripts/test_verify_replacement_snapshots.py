"""Exercise the host audit with local files, no ZFS access."""
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_replacement_snapshots as audit


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.dataset = "tank/media"
        self.path = "Public/Library/private-title.mkv"
        self.live = self.root / self.path
        self.live.parent.mkdir(parents=True)
        self.snap = self.root / ".zfs/snapshot"
        self.first = self.snap / "pre_app" / self.path
        self.second = self.snap / "monarr_checkpoint" / self.path
        for p in (self.first, self.second):
            p.parent.mkdir(parents=True)
        self.first.write_bytes(b"abc")
        os.link(self.first, self.second)
        self.row = dict(relative_path=self.path, ino=self.first.stat().st_ino, size_bytes=3)
        self.names = b"tank/media@:init:\t1\ntank/media@pre_app\t2\ntank/media@monarr_checkpoint\t3\n"
        self.stats = b"tank/media\tyes\t100\t200\t70\t30\n"
        dev = self.root.stat().st_dev
        self.mount = f"1 0 {os.major(dev)}:{os.minor(dev)} / {self.root} rw - zfs {self.dataset} rw\n"

    def check_report(self, rows, readonly=True, after=None):
        with patch("builtins.open", return_value=io.StringIO(self.mount)), \
             patch.object(os, "fstatvfs", return_value=SimpleNamespace(f_flag=os.ST_RDONLY if readonly else 0)), \
             patch.object(audit.subprocess, "check_output", side_effect=[self.stats, self.names, after or self.names]) as cmd:
            report = audit.audit(self.dataset, str(self.root), rows)
            self.assertTrue(all(call.args[0][:2] == ["/sbin/zfs", "list"] for call in cmd.call_args_list))
            self.assertNotIn("private-title", json.dumps(report))
            return report

    def test_counts_once_across_snapshots_and_duplicate_receipts(self):
        report = self.check_report([self.row, self.row])
        self.assertEqual([s["held_originals"] for s in report["snapshots"]], [None, 1, 1])
        self.assertEqual(report["held_logical_bytes"], 3)
        self.assertIsNone(report["held_physical_bytes"])
        self.assertEqual(report["used_by_snapshots_bytes"], 30)
        os.link(self.first, self.live)
        self.assertEqual(self.check_report([self.row])["held_originals"], 0)

    def test_no_size_only_or_inode_only_match(self):
        for row in (dict(self.row, ino=1), dict(self.row, size_bytes=4)):
            self.assertEqual(self.check_report([row])["held_logical_bytes"], 0)

    def test_rejects_ambiguous_or_unsafe_paths(self):
        for path in ("Public/../secret", "Public/.zfs/x", "/Public/secret", "Public//x"):
            with self.assertRaises(ValueError):
                self.check_report([dict(self.row, relative_path=path)])
        self.live.parent.rmdir()
        with self.assertRaises(FileNotFoundError):
            self.check_report([self.row])
        self.live.parent.symlink_to(self.first.parent)
        with self.assertRaises(OSError):
            self.check_report([self.row])

    def test_rejects_changed_guid_writable_tree_and_symlink_leaf(self):
        with self.assertRaises(ValueError):
            self.check_report([self.row], after=self.names.replace(b"\t2", b"\t4"))
        with self.assertRaises(ValueError):
            self.check_report([self.row], readonly=False)
        self.second.unlink()
        self.second.symlink_to(self.first)
        with self.assertRaises(ValueError):
            self.check_report([self.row])

    def test_stats_only_still_requires_actual_mount(self):
        report = self.check_report([])
        self.assertEqual(report["snapshot_count"], 3)
        self.assertIsNone(report["held_logical_bytes"])
        self.mount = self.mount.replace(self.dataset, "other/dataset")
        with self.assertRaises(ValueError):
            self.check_report([])


if __name__ == "__main__":
    unittest.main()
