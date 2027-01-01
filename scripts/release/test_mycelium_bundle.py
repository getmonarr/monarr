"""Disposable, offline tests. No Cargo build, native service or local profile is used."""
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from . import mycelium_bundle as release


def fixture(name):
    # Just enough of the native executable header for the platform guard.
    # The version calls are intercepted and never execute these files.
    if platform.system() == "Darwin":
        cpu = 0x100000C if platform.machine() == "arm64" else 0x1000007
        header = b"\xcf\xfa\xed\xfe" + cpu.to_bytes(4, "little") + bytes(4) + (2).to_bytes(4, "little")
    else:
        cpu = 183 if platform.machine() == "aarch64" else 62
        header = b"\x7fELF\x02\x01\x01" + bytes(9) + b"\x02\x00" + cpu.to_bytes(2, "little")
    return header.ljust(64, b"\x00") + name.encode()


def snapshot(folder):
    return {p.relative_to(folder): (p.read_bytes(), p.stat().st_mode, p.stat().st_ino, p.stat().st_ctime_ns)
            for p in folder.rglob("*") if p.is_file()}


class BundleTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.base = Path(work.name).resolve()
        self.bin = self.base / "trusted"
        self.out = self.base / "output"
        self.bin.mkdir(mode=0o700)
        self.out.mkdir(mode=0o700)
        for name in release.PROGRAMS:
            path = self.bin / name
            path.write_bytes(fixture(name))
            path.chmod(0o755)
        self.options = dict(version=release.VERSION, bin_dir=self.bin, trust_local_binaries=True)
        self.versions = {name: release.VERSION for name in release.PROGRAMS}
        self.storage_help = b"Commands:\n  seal-v3  Accept the audited pool\n"
        self.command = subprocess.run
        mock = patch.object(release.subprocess, "run", side_effect=self.probe)
        self.run_probe = mock.start()
        self.addCleanup(mock.stop)

    def probe(self, argv, **kwargs):
        path, option = argv
        self.assertEqual(path.parent, self.bin)
        self.assertIn(option, ("--version", "--help"))
        self.assertEqual(set(kwargs["env"]), {"HOME", "PATH", "TMPDIR"})
        self.assertEqual(kwargs["env"]["HOME"], kwargs["env"]["TMPDIR"])
        self.assertEqual(kwargs["env"]["HOME"], kwargs["cwd"])
        if option == "--help":
            self.assertEqual(path.name, "monarr-storaged")
            output = self.storage_help
        else:
            output = f"{path.name} {self.versions[path.name]}\n".encode()
        return subprocess.CompletedProcess(argv, 0, stdout=output)

    def assemble(self):
        return release.bundle("assemble", out_dir=self.out, **self.options)

    def test_rehearsal_resolves_only_pinned_product_directories(self):
        with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
            from verify_mycelium_coexistence import verified_programs
            info = self.assemble()
            with self.assertRaises(ValueError):
                verified_programs(self.out, "0" * 64)
            resolve, result = verified_programs(self.out, info["manifest_sha256"])
            self.assertEqual(result["executable_sha256"], info["executable_sha256"])
            for name, relative in release.PROGRAMS.items():
                self.assertEqual(resolve(name), self.out / info["release"] / relative)
            with self.assertRaises(KeyError):
                resolve("../monarr")
            program = resolve("myceliumd")
            program.write_bytes(program.read_bytes() + b"changed")
            with self.assertRaises(RuntimeError):
                resolve("myceliumd")

    def test_exact_repeatable_independent_products_and_reuse(self):
        for extra in ("deps/myceliumd-test", "capmail.json", "episode.mkv", "service.key"):
            path = self.bin / extra
            path.parent.mkdir(exist_ok=True)
            path.write_bytes(b"never package")
        # A normal Cargo build may also link one of its exact programs under deps.
        os.link(self.bin / "monarr", self.bin / "deps/monarr-0123456789abcdef")
        result = self.assemble()
        self.assertTrue(result["created"])
        self.assertEqual(self.run_probe.call_count, 6)
        root = self.out / result["release"]
        record = json.loads((root / "manifest.json").read_bytes())
        self.assertFalse(record["signed"])
        journal = record["compatibility"]["pool_journal"]
        self.assertEqual(journal["rollback_floor_after_protection"], 4)
        self.assertEqual(journal["read"], [1, 2, 3, 4])
        self.assertEqual(journal["write"], [2, 4])
        self.assertEqual(journal["requires_audited_upgrade"], [3])
        self.assertEqual(record["executable_sha256"], result["executable_sha256"])
        self.assertEqual(set(record["package_sha256"]), {"monarr", "mycelium", "monarrbt", "monarr-storaged"})
        self.assertEqual(set(root.glob("*/bin/*")), {root / path for path in release.PROGRAMS.values()})
        self.assertEqual(len(list(root.glob("*/bin/monarr-storaged"))), 1)
        self.assertEqual({p.name for p in (root / "mycelium/bin").iterdir()}, {"myceliumd", "mycelium-renewald"})
        for folder in [root, *(root / package for package in release.PACKAGES)]:
            sums = (folder / "SHA256SUMS").read_text().splitlines()
            wanted = {p for p in folder.rglob("*") if p.is_file() and p != folder / "SHA256SUMS"}
            self.assertEqual(len(sums), len(wanted))
            for line in sums:
                checksum, path = line.split("  ")
                wanted.remove(folder / path)
                self.assertEqual(hashlib.sha256((folder / path).read_bytes()).hexdigest(), checksum)
        baseline = snapshot(self.out)
        self.assertFalse(any(b"never package" in data[0] for data in baseline.values()))
        self.assertEqual(self.assemble(), dict(result, created=False))
        self.assertEqual(release.bundle("verify", out_dir=self.out, **self.options), dict(result, created=False))
        self.assertEqual(snapshot(self.out), baseline)
        second = self.base / "another"
        second.mkdir(mode=0o700)
        self.assertEqual(release.bundle("assemble", out_dir=second, **self.options), result)
        self.assertEqual({p: v[:2] for p, v in snapshot(second).items()}, {p: v[:2] for p, v in baseline.items()})

    def test_verify_from_pin_with_no_source_tree_or_execution(self):
        result = self.assemble()
        self.bin.rename(self.base / "offline")
        self.run_probe.reset_mock()
        options = dict(out_dir=self.out, version=release.VERSION)
        self.assertEqual(release.bundle("verify", manifest_sha256=result["manifest_sha256"], **options),
                         dict(result, created=False))
        self.run_probe.assert_not_called()
        for bad in (None, "0" * 64):
            with self.assertRaises(ValueError):
                release.bundle("verify", manifest_sha256=bad, **options)
        # Exercise the isolated command-line verifier against the same inert files.
        output = self.command([sys.executable, "-IB", release.__file__, "verify", "--version",
                               release.VERSION, "--manifest-sha256", result["manifest_sha256"],
                               "--out-dir", self.out], timeout=10, stdout=subprocess.PIPE, check=True)
        self.assertEqual(json.loads(output.stdout), dict(result, created=False))

    def test_old_broker_with_the_same_version_cannot_claim_a_sealed_journal(self):
        self.storage_help = b"Commands:\n  status  Health check\n  help  No seal-v3 command\n"
        with self.assertRaisesRegex(ValueError, "lacks the v3 upgrade"):
            self.assemble()
        self.assertEqual(list(self.out.iterdir()), [])

    def test_version_and_trust_must_be_explicit(self):
        for invalid in (dict(version="0.1.3"), dict(version="../invalid"), dict(trust_local_binaries=False)):
            with self.assertRaises(ValueError):
                release.bundle("assemble", out_dir=self.out, **dict(self.options, **invalid))
        self.run_probe.assert_not_called()
        for name in self.versions:
            with self.subTest(program=name), patch.dict(self.versions, {name: "0.1.3"}), self.assertRaises(ValueError):
                self.assemble()
        self.assertEqual(list(self.out.iterdir()), [])

    def test_invalid_sources_never_probed(self):
        path = self.bin / "monarr"
        for mode in (0o777, 0o644, 0o775):
            path.chmod(mode)
            with self.assertRaises(ValueError):
                self.assemble()
        path.chmod(0o755)
        path.write_bytes(b"#!/bin/sh\nexit 0")
        with self.assertRaises(ValueError):
            self.assemble()
        path.unlink()
        os.link(self.bin / "myceliumd", path)
        with self.assertRaises(ValueError):
            self.assemble()
        path.unlink()
        path.symlink_to(self.bin / "myceliumd")
        with self.assertRaises(ValueError):
            self.assemble()
        path.unlink()
        os.mkfifo(path)
        with self.assertRaises(ValueError):
            self.assemble()
        self.run_probe.assert_not_called()

    def test_refuse_aliases_unsafe_output_and_enrolled_storage(self):
        alias = self.base / "alias"
        alias.symlink_to(self.out)
        for folder in (alias, self.out / ".." / "output", Path("relative"), self.bin):
            with self.assertRaises(ValueError):
                release.bundle("assemble", out_dir=folder, **self.options)
        self.out.chmod(0o755)
        with self.assertRaises(ValueError):
            self.assemble()
        self.out.chmod(0o700)
        unrelated = self.out / "existing"
        unrelated.write_bytes(b"unchanged")
        with self.assertRaises(ValueError):
            self.assemble()
        self.assertEqual(unrelated.read_bytes(), b"unchanged")
        unrelated.unlink()
        (self.base / ".monarr-storage-pool").touch()
        with self.assertRaises(ValueError):
            self.assemble()
        self.run_probe.assert_not_called()

    def test_reject_changed_inputs_while_staging_and_after_success(self):
        original = release.stage
        path = self.bin / "myceliumd"

        def mutate(*args):
            original(*args)
            path.write_bytes(path.read_bytes() + b"new")

        with patch.object(release, "stage", side_effect=mutate), self.assertRaises(ValueError):
            self.assemble()
        self.assertEqual(list(self.out.iterdir()), [])
        self.assemble()
        baseline = snapshot(self.out)
        path.write_bytes(path.read_bytes() + b"again")
        with self.assertRaises(ValueError):
            self.assemble()
        self.assertEqual(snapshot(self.out), baseline)

    def test_change_during_probe_stops_before_running_replacement(self):
        def mutate(*args, **kwargs):
            result = self.probe(*args, **kwargs)
            (self.bin / "myceliumd").write_bytes(b"replacement")
            return result

        self.run_probe.side_effect = mutate
        with self.assertRaisesRegex(ValueError, "changed before version check"):
            self.assemble()
        self.assertEqual(self.run_probe.call_count, 1)
        self.assertEqual(list(self.out.iterdir()), [])

    def test_same_version_different_build_cannot_replace_or_reuse_pinned_set(self):
        original = self.assemble()
        other = self.base / "other"
        other.mkdir(mode=0o700)
        (self.bin / "monarr-storaged").write_bytes(fixture("another build"))
        with self.assertRaises(ValueError):
            release.bundle("assemble", out_dir=other, manifest_sha256=original["manifest_sha256"], **self.options)
        self.assertEqual(list(other.iterdir()), [])
        replacement = release.bundle("assemble", out_dir=other, **self.options)
        self.assertNotEqual(original["manifest_sha256"], replacement["manifest_sha256"])
        with self.assertRaises(ValueError):
            release.bundle("verify", version=release.VERSION, out_dir=other,
                           manifest_sha256=original["manifest_sha256"])

    def test_never_repair_or_follow_modified_output(self):
        result = self.assemble()
        root = self.out / result["release"]
        for name in ("manifest.json", "SHA256SUMS", "mycelium/manifest.json",
                     "monarrbt/bin/monarrbt", "monarr/extra", "mycelium/bin/test-helper"):
            path = root / name
            prior = path.read_bytes() if path.exists() else None
            path.write_bytes((prior or b"") + b"changed")
            with self.subTest(path=name), self.assertRaises(ValueError):
                self.assemble()
            self.assertEqual(path.read_bytes(), (prior or b"") + b"changed")
            if prior is None:
                path.unlink()
            else:
                path.write_bytes(prior)
        path = root / "monarr/bin/monarr"
        path.chmod(0o755)
        with self.assertRaises(ValueError):
            self.assemble()
        path.unlink()
        path.symlink_to(self.bin / "monarr")
        with self.assertRaises(ValueError):
            self.assemble()
        path.unlink()
        os.link(self.bin / "monarr", path)
        with self.assertRaises(ValueError):
            self.assemble()


if __name__ == "__main__":
    unittest.main()
