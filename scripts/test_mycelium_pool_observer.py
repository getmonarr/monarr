"""Exercise the quorum revision barrier and namespace assertions in disposable folders."""
from copy import deepcopy
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

from verify_mycelium_quorum import check_revision_pins, observe_transfer, stop
from verify_mycelium_standalone import changes


def writer(phase):
    def pause(name):
        Path(f"{name}.ready").write_bytes(b"1")
        while not Path(f"{name}.go").exists():
            time.sleep(.01)

    def canary(directory):
        probe = Path("pools", directory, "empty-canary")
        probe.touch(exist_ok=False)
        probe.unlink()

    pause("adopt")
    if phase == "before":
        canary("d")
    if phase == "source":
        canary("s")
    pause("initial-grants")
    pause("allocate")
    Path("pools/d/file").touch(exist_ok=False)
    if phase == "early":
        Path("pools/d/file").write_bytes(b"canary")
    pause("resume")
    if phase == "after":
        canary("d")


class QuorumRevisionTests(unittest.TestCase):
    def setUp(self):
        def journals(revision):
            binding = dict(day=101, rev=revision, key_digest=f"key-{revision}",
                           epoch_digest=f"epoch-{revision}", governance_digest="roster")
            return [dict(epoch=dict(member="sender", history=["roster"], binding=binding.copy()))
                    for _ in range(3)] + [dict(nonces={"retired": 1})]

        self.before, self.after = journals(1), journals(2)

    def test_only_the_two_active_witnesses_and_coordinator_advance(self):
        check_revision_pins(self.before, self.after)
        for index in range(3):
            with self.subTest(stale=index), self.assertRaises(AssertionError):
                stale = self.after.copy()
                stale[index] = self.before[index]
                check_revision_pins(self.before, stale)
        self.after[3]["nonces"]["new"] = 2
        with self.assertRaisesRegex(AssertionError, "retired witness"):
            check_revision_pins(self.before, self.after)

    def test_matching_journals_still_need_a_new_key_and_unchanged_authority(self):
        for field, value in (("rev", 3), ("day", 102), ("key_digest", "key-1"),
                             ("epoch_digest", "epoch-1"), ("governance_digest", "other")):
            with self.subTest(field=field), self.assertRaises(AssertionError):
                wrong = deepcopy(self.after)
                for journal in wrong[:3]:
                    journal["epoch"]["binding"][field] = value
                check_revision_pins(self.before, wrong)


class PoolObserverTests(unittest.TestCase):
    def test_seed_write_and_restore_is_visible_between_scans(self):
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "seed"
            path.write_bytes(b"abc")
            with changes(path) as changed:
                self.assertEqual(path.read_bytes(), b"abc")
                self.assertFalse(changed())
                with path.open("r+b", buffering=0) as writer:
                    writer.write(b"d")
                    writer.seek(0)
                    writer.write(b"a")
                self.assertEqual(path.read_bytes(), b"abc")
                self.assertTrue(changed())

    def test_directory_can_receive_data_without_new_entry(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            partial = root / "partial"
            partial.touch()
            with changes(root) as changed:
                partial.write_bytes(b"next block")
                self.assertFalse(changed())

    def check_phase(self, phase):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            for name in ("s", "d"):
                (root / "pools" / name).mkdir(parents=True)
            (root / "pools/s/original.bin").touch()
            proc = subprocess.Popen(
                [sys.executable, "-B", str(Path(__file__).resolve()), "--writer", phase],
                cwd=root, stdout=subprocess.PIPE,
            )
            callbacks = []

            def release_revision():
                self.assertTrue((root / "initial-grants.ready").exists())
                self.assertFalse((root / "initial-grants.go").exists())
                self.assertFalse((root / "allocate.ready").exists())
                callbacks.append(phase)
                if phase == "renewal":
                    transient = root / "pools/d/empty-canary"
                    transient.touch(exist_ok=False)
                    transient.unlink()

            try:
                observe_transfer(root, proc, release_revision)
                self.assertEqual(callbacks, [phase])
                self.assertEqual(proc.returncode, 0)
            finally:
                stop(proc)

    def test_only_the_first_allocation(self):
        self.check_phase("clean")

    def test_early_data_before_observation(self):
        with self.assertRaisesRegex(AssertionError, "data arrived before monitoring"):
            self.check_phase("early")

    def test_transient_source_entry(self):
        with self.assertRaisesRegex(AssertionError, "source namespace"):
            self.check_phase("source")

    def test_transient_denied_receiver_entry(self):
        with self.assertRaisesRegex(AssertionError, "allocation before"):
            self.check_phase("before")

    def test_transient_receiver_entry_during_permit_renewal(self):
        with self.assertRaisesRegex(AssertionError, "allocation before"):
            self.check_phase("renewal")

    def test_transient_receiver_entry_on_resume(self):
        with self.assertRaisesRegex(AssertionError, "receiver namespace"):
            self.check_phase("after")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    if len(sys.argv) == 3 and sys.argv[1] == "--writer":
        writer(sys.argv[2])
    else:
        unittest.main()
