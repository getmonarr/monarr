"""Isolated, synthetic hardlink and operator callback tests. No server required."""
from copy import deepcopy
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verified_qbit as q


class ProjectionTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        base = Path(temp.name).resolve()
        library = base / "library"
        library.mkdir()
        self.download = base / "incoming"
        self.download.mkdir()
        self.journal = base / "receipts"
        self.video = library / "feature.mkv"
        self.video.write_bytes(b"verified")
        self.link = self.download / "release.mkv"
        os.link(self.video, self.link)
        s = q.stamp(self.video)
        self.proofs = {str(self.video): dict(zip(q.STAMPS, s), mid="file", kind="movie",
            root=str(library), owner="movie", sha256=hashlib.sha256(b"verified").hexdigest())}
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.executescript("""
          CREATE TABLE torrent_attempts_v41(job_id,info_hash);
          CREATE TABLE torrent_attempts(info_hash,job_id,driver,instance_id,category,remote_id,
                                        generation,ended_at,submission_state,v2_hash);
          CREATE TABLE transfer_resolution_holds(source,row_key);
          CREATE TABLE transfer_bindings(id,info_hash,attempt_id,catalog_item_id,state,
                                         blocklisted,hnr_protected,release_title);
          CREATE TABLE transfer_file_bindings(info_hash,file_index,media_file_id,binding_id,
                                         catalog_item_id,dev,ino,size_bytes,relative_path,imported_at);
          CREATE TABLE media_files(id,path,catalog_item_id,superseded,dev,ino,size_bytes);
          CREATE TABLE catalog_items(id,kind,root_path);
          CREATE TABLE media_file_revisions(media_file_id,sha256,stat_token);
          CREATE TABLE kv_settings(key,value_json);
          CREATE TABLE grab_history(info_hash,outcome);
          CREATE TABLE blocklist_entries(info_hash,source_title);
          CREATE TABLE release_blocklist(info_hash,active);
          CREATE TABLE release_reservations(info_hash,ended_at,state);
          CREATE TABLE torrent_repair_intents(failed_info_hash,state);
          CREATE TABLE crossseed_records(source_info_hash,candidate_info_hash);
        """)
        self.db.execute("INSERT INTO catalog_items VALUES('movie','movie',?)", (str(library),))
        self.db.execute("INSERT INTO media_files VALUES('file',?,'movie',0,?,?,?)",
                        (str(self.video), *s[:3]))
        self.h = "b" * 40
        self.cfg = dict(instance_id="qbit", url="local", mode="external", reachable=True,
                        read_only=False, path_mappings=[], allowed_write_categories=["movies"],
                        freshness={"state": "fresh", "consecutive_failures": 0})
        self.pilot = dict(item_id="pilot", root=str(base/"pilot"), save_path=str(base/"test"),
                          category="protected", generation="a"*32)
        self.live = dict(id=self.h, info_hash=self.h, backend="qbittorrent", name="name",
                         instance_id="qbit", added_at="2026-12-16T17:00:00Z", state="seeding",
                         client_state="stalledUP", tags=["my-tag"], category="movies", progress=1,
                         amount_left=0, has_metadata=True, save_path=str(self.download),
                         total_bytes=8, content_path=str(self.link),
                         files=[dict(index=0, path=str(self.link), size_bytes=8, verified_bytes=8,
                                     progress=1.0, priority="normal")])
        self.calls = []
        self.args = dict(instance=lambda: deepcopy(self.cfg), roots=[self.download], pilot=self.pilot,
                         inspect=lambda h: {"info": deepcopy(self.live)})

    def preview(self):
        listing = deepcopy(self.live)
        listing["files"] = []  # Listing rows cannot be used in place of inspect.
        return q.preview(self.db, [listing], self.proofs, **self.args)

    def batch(self, body):
        self.calls.append(body)
        self.assertEqual(body["instance_id"], "qbit")
        self.assertEqual(body["hashes"], [self.h])
        self.assertEqual(body["action"], {"action": "add_tags", "tags": [q.TAG]})
        if not body["dry_run"]:
            self.live["tags"].append(q.TAG)
        return {**body, "affected_transfers": 1, "ok": True}

    def apply(self, plan, fn=None):
        return q.apply(self.db, plan, self.proofs, **self.args, batch=fn or self.batch,
                       journal=self.journal)

    def test_only_exact_hardlinks_get_a_tag_and_idempotent_readback(self):
        plan = json.loads(json.dumps(self.preview()))
        self.assertEqual(plan["counts"], {"eligible": 1})
        self.assertEqual(self.apply(plan), {"counts": {"added": 1}, "paths": [str(self.video)]})
        self.assertEqual(self.apply(plan)["counts"], {"present": 1})
        self.assertEqual([x["dry_run"] for x in self.calls], [True, False])
        self.assertEqual(self.live["tags"], ["my-tag", q.TAG])
        self.assertEqual(self.preview()["counts"], {"present": 1})
        self.assertEqual([json.loads(line)["state"] for line in self.journal.read_text().splitlines()],
                         ["pending", "confirmed"])
        self.live["tags"].remove(q.TAG)
        with self.assertRaisesRegex(q.Hold, "removed_externally"):
            self.apply(plan)

    def test_held_unmanaged_marker_pilot_stale_and_incomplete_files(self):
        for field, value, reason in (
            ("tags", ["monarr-unresolved"], "unresolved_marker"),
            ("category", "TV/Protected", "reserved_pilot"),
            ("progress", .999, "not_complete"),
            ("tags", [q.TAG.lower()], "ambiguous_tag"),
            ("save_path", str(self.video.parent), "outside_roots"),
        ):
            with self.subTest(field=field):
                old = self.live[field]
                self.live[field] = value
                self.assertEqual(self.preview()["counts"], {reason: 1})
                self.live[field] = old
        self.db.execute("INSERT INTO transfer_resolution_holds VALUES('slot',?)", (self.h+":4",))
        self.assertEqual(self.preview()["counts"], {"resolution_hold": 1})
        self.db.execute("DELETE FROM transfer_resolution_holds")
        self.cfg["freshness"]["state"] = "stale"
        with self.assertRaisesRegex(q.Hold, "client_stale"):
            self.preview()
        self.cfg["freshness"]["state"] = "fresh"
        self.live["files"][0]["priority"] = "do_not_download"
        self.assertEqual(self.preview()["counts"], {"unselected_media": 1})
        self.assertFalse(self.calls)

    def test_an_additional_unproven_video_prevents_whole_torrent_tag(self):
        other = self.download / "part2.mkv"
        other.write_bytes(self.video.read_bytes())
        self.live["total_bytes"] = 16
        self.live["files"].append({**self.live["files"][0], "index": 1, "path": str(other)})
        plan = self.preview()
        self.assertEqual(plan["counts"], {"missing_proof": 1})
        self.assertEqual(plan["paths"], {str(self.video): ["missing_proof"]})
        self.apply(plan)
        self.assertFalse(self.calls)
        other.unlink()
        other.symlink_to(self.video)
        self.assertEqual(self.preview()["counts"], {"unsafe_path": 1})

    def test_drift_after_dry_run_stops_publication(self):
        def mutate(body):
            result = self.batch(body)
            self.live["tags"].append("new")
            return result
        with self.assertRaisesRegex(q.Hold, "plan_changed"):
            self.apply(self.preview(), mutate)
        self.assertEqual(len(self.calls), 1)
        self.assertNotIn(q.TAG, self.live["tags"])

    def test_unknown_batch_outcome_is_held_after_restart(self):
        def lose_reply(body):
            result = self.batch(body)
            if not body["dry_run"]:
                raise TimeoutError()
            return result
        plan = self.preview()
        with self.assertRaises(TimeoutError):
            self.apply(plan, lose_reply)
        with self.assertRaisesRegex(q.Hold, "review_pending"):
            self.apply(plan)
        self.assertEqual(len(self.calls), 2)

    def groups(self):
        self.group = {c*40: dict(deepcopy(self.live), info_hash=c*40, id=c*40)
                      for c in "badc"}
        self.args["inspect"] = lambda h: {"info": deepcopy(self.group[h])}
        return q.preview(self.db, self.group.values(), self.proofs, **self.args)

    def add_group(self, body):
        self.calls.append(body)
        self.assertEqual(body["instance_id"], "qbit")
        self.assertEqual(body["action"], {"action": "add_tags", "tags": [q.TAG]})
        if not body["dry_run"]:
            for h in body["hashes"]:
                self.group[h]["tags"].append(q.TAG)
        return {**body, "affected_transfers": len(body["hashes"]), "ok": True,
                "hashes": body["hashes"][::-1]}

    def grouped(self, plan, fn=None, size=2, limit=None):
        return q.apply(self.db, plan, self.proofs, **self.args, batch=fn or self.add_group,
                       journal=self.journal, group_size=size, limit=limit)

    def test_bounded_groups_respect_single_receipts_limit_and_sorted_replies(self):
        plan = self.groups()
        self.grouped(plan, size=1, limit=1)
        self.calls.clear()
        self.assertEqual(self.grouped(plan, limit=2)["counts"], {"present": 1, "added": 2})
        self.assertEqual([body["dry_run"] for body in self.calls], [True, False])
        self.assertEqual(self.calls[1]["hashes"], ["a"*40, "d"*40])
        self.assertEqual(self.grouped(plan)["counts"], {"present": 3, "added": 1})
        self.assertEqual(self.calls[-1]["hashes"], ["c"*40])
        self.assertTrue(all(row["tags"] == ["my-tag", q.TAG] for row in self.group.values()))

    def test_changed_last_member_aborts_whole_group_before_edit(self):
        def mutate(body):
            result = self.add_group(body)
            self.group["c"*40]["tags"].append("new")
            return result
        plan = self.groups()
        with self.assertRaisesRegex(q.Hold, "invalid_group_size"):
            self.grouped(plan, size=17)
        with self.assertRaisesRegex(q.Hold, "plan_changed"):
            self.grouped(plan, mutate, size=4)
        self.assertEqual([body["dry_run"] for body in self.calls], [True])
        self.assertEqual(self.journal.read_text(), "")

    def test_partial_execution_holds_all_members_and_does_not_advance(self):
        def partial(body):
            result = self.add_group(body)
            if not body["dry_run"]:
                self.group[self.h]["tags"].remove(q.TAG)
            return result
        plan = self.groups()
        with self.assertRaisesRegex(q.Hold, "tag_unconfirmed"):
            self.grouped(plan, partial)
        self.assertEqual([json.loads(line)["state"] for line in self.journal.read_text().splitlines()],
                         ["pending", "pending"])
        with self.assertRaisesRegex(q.Hold, "review_pending"):
            self.grouped(plan)
        self.assertEqual(len(self.calls), 2)

    def test_incomplete_dry_run_never_permits_edit(self):
        def missing(body):
            return {**self.add_group(body), "hashes": [self.h]}
        with self.assertRaisesRegex(q.Hold, "batch_unconfirmed"):
            self.grouped(self.groups(), missing)
        self.assertEqual([body["dry_run"] for body in self.calls], [True])

    def test_legacy_binding_demands_an_exact_approved_slot(self):
        self.db.execute("""INSERT INTO transfer_bindings VALUES
                    ('job',?,'','movie','seeding',0,0,'name')""", (self.h,))
        self.db.execute("""INSERT INTO transfer_file_bindings VALUES
                    (?,0,'file','job','movie',?,?,8,'release.mkv','now')""",
                        (self.h, *q.stamp(self.video)[:2]))
        self.assertEqual(self.preview()["counts"], {"eligible": 1})
        self.db.execute("UPDATE transfer_file_bindings SET ino=ino+1")
        self.assertEqual(self.preview()["counts"], {"slot_changed": 1})
        self.db.execute("INSERT INTO transfer_resolution_holds VALUES('binding','job')")
        self.assertEqual(self.preview()["rows"][0]["historical_paths"], [str(self.video)])

    def test_changed_file_with_restored_mtime_loses_eligibility(self):
        plan = self.preview()
        mtime = self.video.stat().st_mtime_ns
        self.link.write_bytes(b"replaced")
        os.utime(self.link, ns=(mtime, mtime))
        with self.assertRaisesRegex(q.Hold, "stale_proof"):
            self.apply(plan)
        self.assertFalse(self.calls)

    def raw_fixture(self):
        self.cfg.update(url="http://127.0.0.1:8085/", instance_id="qbittorrent")
        self.live.update(instance_id="qbittorrent", files=[])
        self.raw = dict(hash=self.h, infohash_v1=self.h, infohash_v2="", state="stalledUP",
                        category="movies", name="name", tags="my-tag",
                        added_on=int(q.datetime.fromisoformat(self.live["added_at"].replace("Z", "+00:00")).timestamp()),
                        size=8, total_size=8, progress=1, amount_left=0,
                        content_path=str(self.link), save_path=str(self.download))
        self.files = [dict(index=0, name="release.mkv", size=8, priority=1, progress=1)]

        def get(endpoint, h=None):
            if endpoint == "version":
                return b"v5.2.3"
            self.assertEqual(h, self.h)
            return {"info": [self.raw], "files": self.files}[endpoint]
        return get

    def test_hydrate_confirm_and_do_not_adopt_the_transfer(self):
        with patch.object(q, "_inventory", self.raw_fixture()):
            self.args["inspect"] = q.readonly_inspect(self.cfg, [self.live])
            plan = self.preview()
            self.assertEqual(plan["counts"], {"eligible": 1})
            self.assertNotIn("monarr_verified", self.args["inspect"](self.h)["info"])

            def monarr(body):
                self.assertEqual(body["instance_id"], "qbittorrent")
                self.assertEqual(body["hashes"], [self.h])
                self.assertEqual(body["action"], {"action": "add_tags", "tags": [q.TAG]})
                if not body["dry_run"]:
                    self.raw["tags"] += ", " + q.TAG
                return {**body, "affected_transfers": 1, "ok": True}
            self.assertEqual(self.apply(plan, monarr)["counts"], {"added": 1})

    def test_client_disagreement_or_unapproved_slot_blocks_tag(self):
        with patch.object(q, "_inventory", self.raw_fixture()):
            self.args["inspect"] = q.readonly_inspect(self.cfg, [self.live])
            with self.assertRaisesRegex(q.Hold, "not_in_monarr"):
                self.args["inspect"]("all")
            for key, value, expected in (
                    ("category", "other", "client_identity_changed"),
                    ("added_on", self.raw["added_on"] + 1, "client_identity_changed"),
                    ("infohash_v1", "a"*40, "client_identity_changed"),
                    ("tags", "new", "client_tags_changed"),
                    ("amount_left", 1, "client_progress_changed"),
                    ("size", 9, "client_progress_changed"),
                    ("total_size", 9, "client_size_changed"),
                    ("state", "downloading", "not_complete")):
                with self.subTest(field=key):
                    old = self.raw[key]
                    self.raw[key] = value
                    self.assertEqual(self.preview()["counts"], {expected: 1})
                    self.raw[key] = old
            self.files[0]["name"] = "../library/feature.mkv"
            self.assertEqual(self.preview()["counts"], {"invalid_slot_path": 1})
            self.cfg["allowed_write_categories"] = ["shows"]
            self.assertEqual(self.preview()["counts"], {"outside_categories": 1})
            self.assertFalse(self.calls)

    def test_loopback_pin_and_get_only_transport(self):
        self.raw_fixture()
        with patch.object(q.http.client, "HTTPConnection") as connection:
            bad = dict(self.cfg, url="http://127.0.0.1:8085@other")
            with self.assertRaisesRegex(q.Hold, "wrong_loopback_client"):
                q.readonly_inspect(bad, [self.live])
            for route, value in (("addTags", self.h), ("files", "all"), ("info", "../foo")):
                with self.assertRaisesRegex(q.Hold, "invalid_inventory_request"):
                    q._inventory(route, value)
            connection.assert_not_called()
            transport = connection.return_value
            response = transport.getresponse.return_value.__enter__.return_value
            response.status = 302
            with self.assertRaisesRegex(q.Hold, "inventory_unavailable"):
                q.readonly_inspect(self.cfg, [self.live])
            connection.assert_called_once_with("127.0.0.1", 8085, timeout=8)
            transport.request.assert_called_once_with("GET", "/api/v2/app/version")
            response.status = 200
            response.read.return_value = b"v5.1.3"
            with self.assertRaisesRegex(q.Hold, "wrong_client_version"):
                q.readonly_inspect(self.cfg, [self.live])
            response.read.return_value = b"[]"
            q._inventory("files", self.h)
            transport.request.assert_called_with("GET", "/api/v2/torrents/files?hash=" + self.h)
            q._inventory("info", self.h)
            transport.request.assert_called_with("GET", "/api/v2/torrents/info?hashes=" + self.h)


if __name__ == "__main__":
    unittest.main()
