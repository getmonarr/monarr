"""Prove that a damaged or incomplete snapshot cannot trigger a partial rollback."""
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from . import restore_set


class RestoreTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.data = root / "data"
        self.backup = root / "backup"
        self.key = root / "separate.key"
        self.data.mkdir()
        self.backup.mkdir()
        self.targets = restore_set.destinations(self.data, self.key)
        manifest = self.backup / "manifest.tsv"
        with manifest.open("w", encoding="utf-8") as f:
            for name, target in self.targets.items():
                target.write_text("candidate " + name)
                src = self.backup / name
                src.write_text("previous " + name)
                src.chmod(0o600)
                f.write(f"{restore_set.digest(src)}\t{name}\t{target}\n")
        self.digest = restore_set.digest(manifest)
        self.wal = self.data / "monarr.db-wal"
        self.wal.write_text("candidate writes")

    def restore(self):
        restore_set.restore(self.backup, self.digest, self.data, self.key)

    def assert_untouched(self):
        for name, path in self.targets.items():
            self.assertEqual(path.read_text(), "candidate " + name)
        self.assertEqual(self.wal.read_text(), "candidate writes")

    def test_damaged_last_key_or_missing_manifest_preserves_every_destination(self):
        (self.backup / "mounted.vault.key").write_text("corrupted")
        with self.assertRaisesRegex(RuntimeError, "damaged"):
            self.restore()
        self.assert_untouched()
        (self.backup / "manifest.tsv").unlink()
        with self.assertRaisesRegex(RuntimeError, "Missing"):
            self.restore()
        self.assert_untouched()

    def test_out_of_space_staging_last_file_keeps_database_key_and_wal(self):
        copy = restore_set.shutil.copy2

        def fail(src, dest):
            if src.name == "mounted.vault.key":
                raise OSError("No space")
            copy(src, dest)

        with patch.object(restore_set.shutil, "copy2", side_effect=fail):
            with self.assertRaisesRegex(OSError, "No space"):
                self.restore()
        self.assert_untouched()
        self.assertFalse(list(self.data.glob(".restore-*")))

    def test_repeat_after_interrupted_rename_restores_complete_set(self):
        replace = restore_set.os.replace

        def interrupt(src, dest):
            if dest == self.key:
                raise OSError("Interrupted")
            replace(src, dest)

        with patch.object(restore_set.os, "replace", side_effect=interrupt):
            with self.assertRaisesRegex(OSError, "Interrupted"):
                self.restore()
        self.restore()
        for name, path in self.targets.items():
            self.assertEqual(path.read_text(), "previous " + name)
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertFalse(self.wal.exists())
        remnants = list(self.data.glob(".failed-candidate-*/monarr.db-wal"))
        self.assertEqual(len(remnants), 1)
        self.assertEqual(remnants[0].read_text(), "candidate writes")
