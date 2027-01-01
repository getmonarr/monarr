"""Exercise the guarded member bootstrap and the single permitted library link."""
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

if __package__:
    from . import mycelium_service_pool as service
    from .mycelium_service_pool import _verify_library_link, changes, identity
else:
    import mycelium_service_pool as service
    from mycelium_service_pool import _verify_library_link, changes, identity


class MemberBootstrapTests(unittest.TestCase):
    """A bad final receipt must leave even the first starter attached."""

    def setUp(self):
        private = tempfile.TemporaryDirectory()
        self.addCleanup(private.cleanup)
        self.root = Path(private.name).resolve()
        self.lab = Mock()
        self.lab.directory.return_value = self.root
        self.lab.active = {"bootstrap": Mock(returncode=0)}
        initial = dict(objects=3, bindings=3, writers=0, allow_writes=False, pool_id="pool")
        self.lab.health.side_effect = [initial, dict(initial, bindings=6), initial]
        self.lab.start.return_value = dict(profile_id="member", storage_pool_id="pool", ready=True,
                                           local_only=True, storage_ready=True, binding_count=0,
                                           peer_configured=False, storage_writable=False)
        self.files, self.receipts, self.replies, broker = [], [], [], []
        for i, starter in enumerate(service.STARTERS):
            receipt = dict(object_id=str(i), size=i + 1, sha256=f"sha{i}", pieces_root=f"root{i}", bindings=1)
            self.receipts.append(receipt)
            self.files.append((self.root / str(i), starter, receipt["sha256"]))
            signed = dict(receipt, bindings=2, verified=True, local_only=True,
                          public_key="member", signature="signed", id=f"{i:032x}")
            self.replies.extend([dict(binding=signed, reused=False), dict(storage_pool_id="pool", binding=signed)])
            broker.append(dict(receipt, bindings=2))
        self.replies.append(dict(binding_count=3))
        self.lab.cli.side_effect = broker + [r for receipt in self.receipts for r in (receipt, receipt)]

    def run_bootstrap(self):
        with patch.object(service, "rpc", side_effect=self.replies):
            return service._bootstrap_bindings(self.lab, "store", self.root, self.files, self.receipts)

    def detached(self):
        return [call.args[-1] for call in self.lab.cli.call_args_list if call.args[-2] == "detach"]

    def test_release_exact_starters(self):
        member, files, _ = self.run_bootstrap()
        self.assertEqual(member, "member")
        self.assertEqual([owner for _, owner, _ in files], [f"mycelium:{i:032x}" for i in range(3)])
        self.assertEqual(self.detached(), list(service.STARTERS))
        self.lab.stop.assert_called_once_with("bootstrap")

    def test_hash_matches_compact_journal_order_and_keeps_episode_order(self):
        for i in range(3):
            self.replies[2 * i]["binding"]["id"] = f"{2 - i:032x}"
        _, files, digest = self.run_bootstrap()
        expected = (b'["member","pool",['
                    b'["00000000000000000000000000000000","2","sha2","root2",3,"signed"],'
                    b'["00000000000000000000000000000001","1","sha1","root1",2,"signed"],'
                    b'["00000000000000000000000000000002","0","sha0","root0",1,"signed"]]]')
        self.assertEqual(digest, hashlib.sha256(expected).hexdigest())
        self.assertEqual([path for path, _, _ in files], [path for path, _, _ in self.files])

    def test_reject_boolean_size_before_detach(self):
        self.replies[0]["binding"]["size"] = True  # Python compares True equal to integer 1.
        with self.assertRaises(AssertionError):
            self.run_bootstrap()
        self.assertFalse(self.detached())

    def test_bad_last_pool_pin_preserves_all_starters(self):
        self.replies[5]["storage_pool_id"] = "other"
        with self.assertRaises(AssertionError):
            self.run_bootstrap()
        self.assertFalse(self.detached())
        self.lab.stop.assert_called_once_with("bootstrap")

    def test_bad_last_signer_preserves_all_starters(self):
        self.replies[4]["binding"]["public_key"] = "other"
        with self.assertRaises(AssertionError):
            self.run_bootstrap()
        self.assertFalse(self.detached())
        self.lab.stop.assert_called_once_with("bootstrap")

    def test_unclean_shutdown_preserves_all_starters(self):
        self.lab.active["bootstrap"].returncode = -15
        with self.assertRaisesRegex(AssertionError, "shut down"):
            self.run_bootstrap()
        self.assertFalse(self.detached())

    def test_unrelated_owner_refused_before_start(self):
        self.files[0] = (self.root / "other", "other", "sha0")
        with self.assertRaises(AssertionError):
            self.run_bootstrap()
        self.lab.start.assert_not_called()
        self.lab.cli.assert_not_called()


class ReceivedPackTests(unittest.TestCase):
    """The measured member must reuse its original received files and signed owners."""

    def setUp(self):
        private = tempfile.TemporaryDirectory()
        self.addCleanup(private.cleanup)
        self.root = Path(private.name).resolve()
        # Exercise a cross-file piece and the short final piece without
        # generating the full 65 MiB used by the timed service rehearsal.
        size = patch.object(service, "SIZE", service.PIECE + len(service.TAIL))
        size.start()
        self.addCleanup(size.stop)
        files, self.original = service._stage(self.root, True)
        self.received, self.files = [], []
        for i, (path, _, digest) in enumerate(files):
            key = f"{3-i:032x}"  # Deliberately different from episode order.
            target = path.rename(self.root / f"mycelium-{key}.bin")
            self.files.append((target, f"mycelium:{key}", digest))
            self.received.append(dict(id=key, sha256=digest, public_key="member", object_id=str(i),
                                      size=target.stat().st_size, bindings=1, verified=True, local_only=True,
                                      signature=f"signed{i}", pieces_root=f"root{i}"))

    def test_reconstruct_original_pack_without_writes_or_renames(self):
        original = service.inventory(self.root)
        with changes(self.root, *original) as changed:
            files, info = service._files(self.root, True, self.received)
            self.assertEqual(info, self.original)
            self.assertEqual(files, self.files)
            self.assertEqual(service.inventory(self.root), original)
            self.assertFalse(changed())

    def test_reject_incomplete_reordered_repeated_or_mismatched_pack(self):
        first, middle, last = self.received
        for received in ([first, middle], [middle, first, last], [first, middle, first],
                         [first, middle, dict(last, sha256="0" * 64)]):
            with self.subTest(ids=[item["id"] for item in received]), self.assertRaises(AssertionError):
                service._files(self.root, True, received)

    def test_reject_extra_file_or_alias(self):
        extra = self.root / "extra"
        extra.touch()
        with self.assertRaises(AssertionError):
            service._files(self.root, True, self.received)
        extra.unlink()
        os.link(self.files[0][0], extra)
        with self.assertRaises(AssertionError):
            service._files(self.root, True, self.received)

    def inspect(self, *, changed_transfer=None, changed_binding=None):
        lab = Mock()
        lab.directory.return_value = self.root
        lab.active = {"bootstrap": Mock(returncode=0)}
        lab.health.return_value = dict(objects=3, bindings=3, writers=0, allow_writes=False, pool_id="pool")
        lab.start.return_value = dict(profile_id="member", storage_pool_id="pool", ready=True,
                                      local_only=True, storage_ready=True, binding_count=3,
                                      peer_configured=False, storage_writable=False)
        receipts = [{k: b[k] for k in ("object_id", "size", "sha256", "pieces_root", "bindings")}
                    for b in self.received]
        lab.cli.side_effect = receipts
        transfers = [dict(id=b["id"], offset=b["size"], size=b["size"], state="verified", received=True)
                     for b in self.received]
        transfers[-1].update(changed_transfer or {})
        replies = [dict(next=None, transfers=transfers)]
        replies.extend(dict(storage_pool_id="pool", binding=b.copy()) for b in self.received)
        replies[-1]["binding"].update(changed_binding or {})
        replies.append(dict(binding_count=3))
        with patch.object(service, "rpc", side_effect=replies) as control:
            # Run these checks outside assertRaises so an unexpected bind,
            # adoption or detach cannot masquerade as the expected refusal.
            self.addCleanup(self.assert_inspections_only, lab, control)
            return service._bootstrap_bindings(lab, "store", self.root, self.files, receipts, self.received)

    def assert_inspections_only(self, lab, control):
        lab.stop.assert_called_once_with("bootstrap")
        for call in lab.cli.call_args_list:
            self.assertEqual(call.args[-2], "inspect")
        for call in control.call_args_list:
            self.assertIn(call.args[1] or call.kwargs["request"]["action"], ("transfers", "inspect", "status"))

    def test_verify_received_slots_without_rebinding(self):
        member, files, digest = self.inspect()
        self.assertEqual(member, "member")
        self.assertEqual(files, self.files)
        # Journal order is the reverse of these three episode slots.
        rows = [[b["id"], b["object_id"], b["sha256"], b["pieces_root"], b["size"], b["signature"]]
                for b in reversed(self.received)]
        evidence = json.dumps(["member", "pool", rows], separators=(",", ":")).encode("ascii")
        self.assertEqual(digest, hashlib.sha256(evidence).hexdigest())

    def test_reject_local_incomplete_or_substituted_transfer(self):
        for change in (dict(received=False), dict(state="receiving"), dict(offset=0), dict(id="f" * 32)):
            with self.subTest(change=change), self.assertRaises(AssertionError):
                self.inspect(changed_transfer=change)

    def test_reject_changed_receipt_on_final_inspection(self):
        for change in (dict(signature="other"), dict(public_key="other"), dict(object_id="other")):
            with self.subTest(change=change), self.assertRaises(AssertionError):
                self.inspect(changed_binding=change)


class LibraryLinkTests(unittest.TestCase):
    def setUp(self):
        private = tempfile.TemporaryDirectory()
        self.addCleanup(private.cleanup)
        self.root = Path(private.name).resolve()
        self.source = self.root / "episode"
        self.source.write_bytes(b"synthetic")
        self.alias = self.root / "Library" / "Episode 2.mkv"
        self.alias.parent.mkdir()
        self.expected = dict.fromkeys((self.source, self.alias), identity(self.source))

    def verify(self, changed):
        _verify_library_link(changed, self.root, self.source, self.alias, self.expected)

    def test_exact_link_and_continuous_replay_watch(self):
        with changes(self.source, self.alias.parent) as changed:
            self.assertFalse(changed())
            os.link(self.source, self.alias)
            self.verify(changed)
            self.assertFalse(changed())
            self.alias.unlink()
            os.link(self.source, self.alias)
            self.assertTrue(changed())

    def test_empty_transient_entry_during_preview(self):
        with changes(self.source, self.alias.parent) as changed:
            self.alias.touch()
            self.alias.unlink()
            self.assertTrue(changed())

    def test_missing_link(self):
        with changes(self.source, self.alias.parent) as changed:
            with self.assertRaises(AssertionError):
                self.verify(changed)

    def test_wrong_name_even_when_directory_event_coalesces(self):
        with changes(self.source, self.alias.parent) as changed:
            os.link(self.source, self.alias.with_name("wrong.mkv"))
            with self.assertRaises(AssertionError):
                self.verify(changed)

    def test_write_and_restore_through_new_name(self):
        with changes(self.source, self.alias.parent) as changed:
            os.link(self.source, self.alias)
            with self.alias.open("r+b", buffering=0) as writer:
                writer.write(b"x")
                writer.seek(0)
                writer.write(b"s")
            self.assertEqual(self.source.read_bytes(), b"synthetic")
            with self.assertRaisesRegex(AssertionError, "import events"):
                self.verify(changed)

    @unittest.skipUnless(sys.platform.startswith("linux"), "inotify reports each directory entry")
    def test_transient_unrelated_entry_during_link(self):
        with changes(self.source, self.alias.parent) as changed:
            os.link(self.source, self.alias)
            other = self.alias.with_name("empty")
            other.touch()
            other.unlink()
            with self.assertRaisesRegex(AssertionError, "import events"):
                self.verify(changed)


if __name__ == "__main__":
    unittest.main()
