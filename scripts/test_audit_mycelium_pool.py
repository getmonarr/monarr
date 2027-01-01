"""Black-box inventory checks on disposable files outside any managed pool."""
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest


TOOL = Path(__file__).with_name("audit_mycelium_pool.py").resolve()


@unittest.skipUnless(os.name == "posix", "requires Unix file identities")
class PoolAuditTests(unittest.TestCase):
    def setUp(self):
        area = tempfile.TemporaryDirectory()
        self.addCleanup(area.cleanup)
        self.area = Path(area.name).resolve()
        self.pool = self.area / "private-pool"
        self.pool.mkdir(mode=0o700)
        self.seed = self.pool / "private-original"
        self.seed.write_bytes(b"sample-1")
        self.baseline = self.area / "before.json"

    def snapshot(self):
        # Ignore access times, which can change on ordinary reads. Include
        # directories to catch a temporary entry even if it was removed.
        result = {}
        for path in [self.area, *self.area.rglob("*")]:
            s = path.lstat()
            result[path] = (
                s.st_dev, s.st_ino, s.st_mode, s.st_nlink, s.st_size,
                s.st_mtime_ns, s.st_ctime_ns,
                path.read_bytes() if stat.S_ISREG(s.st_mode) else None,
            )
        return result

    def audit(self, *, compare=False, expected=0):
        cmd = [sys.executable, "-B", str(TOOL), "--root", str(self.pool)]
        if compare:
            cmd.extend(["--compare", str(self.baseline)])
        before = self.snapshot()
        proc = subprocess.run(cmd, capture_output=True, timeout=10)
        self.assertEqual(self.snapshot(), before)
        self.assertNotIn(b"private-", proc.stdout + proc.stderr)
        self.assertNotIn(b"sample-1", proc.stdout + proc.stderr)
        if expected is None:
            self.assertIn(proc.returncode, (1, 2), proc.stderr)
        else:
            self.assertEqual(proc.returncode, expected, proc.stderr)
        report = json.loads(proc.stdout)
        self.assertIs(report["ok"], proc.returncode == 0)
        return report

    def record(self):
        report = self.audit()
        self.assertIsInstance(report["entries"], list)
        self.assertTrue(report["entries"])
        self.baseline.touch(mode=0o600)
        self.baseline.write_text(json.dumps(report))

    def test_aliases_and_same_size_new_files_preserve_incumbents(self):
        self.record()
        library = self.pool / "private-library"
        library.mkdir(mode=0o700)
        os.link(self.seed, library / "private-alias")
        (library / ".private-hidden").write_bytes(b"sample-2")
        report = self.audit(compare=True)
        self.assertIs(report["incumbents_preserved"], True)
        self.assertEqual(report["physical_files"], 2)
        self.assertEqual(report["names"], 3)
        self.assertEqual(report["extra_aliases"], 1)
        self.assertEqual(report["logical_bytes"], 16)
        self.assertEqual(report["duplicate_files"], 0)

    def test_equal_bytes_in_distinct_inodes_conflict_even_when_hidden(self):
        # Independent test data deliberately models a pre-existing conflict.
        (self.pool / ".private-hidden").write_bytes(b"sample-1")
        (self.pool / "private-another").write_bytes(b"sample-1")
        os.link(self.seed, self.pool / "private-alias")
        report = self.audit(expected=2)
        self.assertEqual(report["physical_files"], 3)
        self.assertEqual(report["extra_aliases"], 1)
        self.assertEqual(report["duplicate_files"], 2)
        self.assertEqual(report["logical_bytes"], 24)

    def test_empty_files_count_once_per_inode(self):
        empty = self.pool / "private-empty"
        empty.touch()
        os.link(empty, self.pool / "private-empty-alias")
        report = self.audit()
        self.assertEqual(report["physical_files"], 2)
        self.assertEqual(report["logical_bytes"], 8)
        self.assertEqual(report["extra_aliases"], 1)
        (self.pool / "private-other-empty").touch()
        self.assertEqual(self.audit(expected=2)["duplicate_files"], 1)

    def test_renamed_original_is_a_lost_binding(self):
        self.record()
        self.seed.rename(self.pool / "private-moved")
        self.assertIs(self.audit(compare=True, expected=2)["incumbents_preserved"], False)

    def test_lost_alias_holds_even_if_the_original_remains(self):
        alias = self.pool / "private-alias"
        os.link(self.seed, alias)
        self.record()
        alias.unlink()
        self.assertIs(self.audit(compare=True, expected=2)["incumbents_preserved"], False)

    def test_replacement_with_identical_contents_changes_identity(self):
        self.record()
        other = self.pool / "private-other"
        other.touch()
        self.assertNotEqual(other.stat().st_ino, self.seed.stat().st_ino)
        other.replace(self.seed)
        self.seed.write_bytes(b"sample-1")
        self.assertIs(self.audit(compare=True, expected=2)["incumbents_preserved"], False)

    def test_changed_bytes_with_same_size_inode_and_mtime(self):
        self.record()
        prior = self.seed.stat()
        self.seed.write_bytes(b"sample-2")
        os.utime(self.seed, ns=(prior.st_atime_ns, prior.st_mtime_ns))
        self.assertEqual(self.seed.stat().st_ino, prior.st_ino)
        self.assertIs(self.audit(compare=True, expected=2)["incumbents_preserved"], False)

    def test_symlinks_are_never_valid_inventory(self):
        link = self.pool / "private-link"
        for target in (self.seed, self.area, self.area / "private-missing"):
            with self.subTest(target=target):
                link.symlink_to(target)
                self.audit(expected=None)
                link.unlink()

    def test_external_alias_requires_a_common_root(self):
        os.link(self.seed, self.area / "private-outside")
        self.audit(expected=None)

    def test_invalid_baseline_does_not_fall_back_to_initial_scan(self):
        self.audit(compare=True, expected=None)
        self.baseline.touch(mode=0o600)
        for value in ("{", "{}", '{"ok": true, "entries": [null]}'):
            with self.subTest(value=value):
                self.baseline.write_text(value)
                self.audit(compare=True, expected=None)

    def test_baseline_truncation_or_forged_counts(self):
        self.record()
        original = json.loads(self.baseline.read_bytes())
        for field, value in (("entries", []), ("physical_files", 0), ("ok", False)):
            self.baseline.write_text(json.dumps({**original, field: value}))
            self.audit(compare=True, expected=1)

    def test_baseline_permissions_and_links(self):
        self.record()
        self.baseline.chmod(0o644)
        self.audit(compare=True, expected=1)
        self.baseline.chmod(0o600)
        os.link(self.baseline, self.area / "private-report-alias")
        self.audit(compare=True, expected=1)

    def test_enrollment_then_allocation_retains_pool_identity(self):
        self.record()
        marker = self.pool / ".monarr-storage-pool"
        marker.write_bytes(b"a" * 32 + b"b" * 32)
        self.assertEqual(self.audit(compare=True)["physical_files"], 1)
        self.record()
        marker.write_bytes(b"a" * 32 + b"c" * 32)
        self.audit(compare=True)
        marker.write_bytes(b"b" * 64)
        self.audit(compare=True, expected=2)
        marker.write_bytes(b"broken")
        self.audit(compare=True, expected=1)
        marker.unlink()
        self.audit(compare=True, expected=2)


if __name__ == "__main__":
    unittest.main()
