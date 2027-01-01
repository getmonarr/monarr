"""Isolated Plex metadata tests. No real client or media is opened."""
from copy import deepcopy
import json
from pathlib import Path
import sys
import tempfile
import unittest
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verified_plex as p


class Stub(p.Plex):
    machine = "fixture"

    def __init__(self):
        self.rows = {}
        self.calls = []
        self.fault = ""

    def _request(self, path, method="GET", extra=None):
        u = urlsplit(path)
        if u.path == "/identity":
            return {"machineIdentifier": self.machine}
        if u.path == "/library/sections":
            return {"Directory": [dict(key=str(i), type=kind, uuid=f"s{i}",
                                       Location=[dict(path="/data/Library")])
                                  for i, kind in enumerate(("movie", "show"), 1)]}
        if u.path.startswith("/library/metadata/"):
            return {"size": 1, "Metadata": [deepcopy(self.rows[u.path.split("/")[-1]])]}
        query = parse_qs(u.query, strict_parsing=True)
        key = u.path.split("/")[3]
        if method == "GET":
            rows = [v for v in self.rows.values() if str(v["librarySectionID"]) == key]
            return dict(totalSize=len(rows), size=len(rows), Metadata=deepcopy(rows))
        self.calls.append((u.path, query))
        item = self.rows[query["id"][0]]
        if self.fault == "ignore":
            return
        if "label[0].tag.tag" in query:
            item["Label"].append(dict(id=99, tag=p.LABEL))
        else:
            item["Label"] = [l for l in item["Label"] if l["tag"] != p.LABEL]
        if self.fault != "no_version":
            item["updatedAt"] = item.get("updatedAt", 50) + 1
        if self.fault == "timeout":
            raise TimeoutError()
        if self.fault == "unrelated_change":
            item["Label"].pop(0)


class LabelsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.journal = Path(tmp.name) / "journal"
        self.api, self.proofs = Stub(), {}

    def add(self, rating, tv=False):
        root = f"/data/Library/owner{rating}"
        path = root + "/one.mkv"
        self.proofs[path] = dict(size=300, dev=1, ino=rating, ctime_ns=1, mtime_ns=2, mid=str(rating),
                                 owner=str(rating), kind="tv" if tv else "movie", root=root,
                                 sha256="a"*64)
        row = dict(ratingKey=str(rating), librarySectionID=2 if tv else 1, updatedAt=50,
                   type="episode" if tv else "movie", guid=f"plex://fixture/{rating}",
                   Media=[dict(Part=[dict(file=path, size=300)])], Label=[dict(id=1, tag="Family")])
        if tv:
            row.update(grandparentRatingKey="110", parentIndex=1, index=2)
        self.api.rows[str(rating)] = row
        return row, path

    def preview(self):
        self.plan = json.loads(json.dumps(p.preview(self.api, self.proofs)))
        self.assertEqual(self.api.calls, [])
        return self.plan

    def run_apply(self, check=lambda path, proof: True, **options):
        return [r["status"] for r in p.apply(self.api, self.plan, self.proofs, self.journal, check, **options)]

    def undo(self):
        return [r["status"] for r in p.rollback(self.api, self.plan, self.journal)]

    def test_delta_only_one_item_at_a_time_resume_and_return(self):
        movie, _ = self.add(3)
        episode, _ = self.add(4, tv=True)
        present, _ = self.add(5)
        present["Label"].append(dict(id=2, tag=p.LABEL))
        self.assertEqual(self.preview()["summary"]["present_paths"], 1)
        self.assertEqual(self.run_apply(limit=1), ["added"])
        self.assertEqual(self.run_apply(), ["confirmed", "added"])
        self.assertEqual(self.run_apply(), ["confirmed", "confirmed"])
        self.assertEqual(len(self.api.calls), 2)
        for (uri, query), key, kind, rating in zip(self.api.calls, "12", "14", "34"):
            self.assertEqual(uri, f"/library/sections/{key}/all")
            self.assertEqual(query, {"id": [rating], "type": [kind], "label[0].tag.tag": [p.LABEL]})
        episode["updatedAt"] += 1
        self.assertEqual(self.undo(), ["removed", "held"])
        self.assertEqual(self.api.calls[-1][1], {"id": ["3"], "type": ["1"], "label[].tag.tag-": [p.LABEL]})
        self.assertEqual(movie["Label"], [dict(id=1, tag="Family")])
        self.assertEqual(len(present["Label"]), 2)
        self.assertEqual(len(episode["Label"]), 2)
        self.assertEqual(self.run_apply(), ["held", "held"])
        self.assertEqual(len(self.api.calls), 3)

    def pair(self):
        first, path = self.add(1, tv=True)
        second = deepcopy(first)
        second.update(ratingKey="2", index=3, guid="plex://fixture/2")
        self.api.rows["2"] = second
        return first, second, path

    def test_same_show_season_and_file_count_once_after_both_confirmed(self):
        _, _, path = self.pair()
        plan = self.preview()
        self.assertEqual(plan["summary"]["eligible_items"], 2)
        self.assertEqual(plan["summary"]["eligible_paths"], 1)
        args = self.api, plan, self.proofs, self.journal, lambda path, proof: True
        self.assertEqual([r["covered_paths"] for r in p.apply(*args, limit=1)], [[]])
        self.assertEqual([(r["status"], r["covered_paths"]) for r in p.apply(*args)],
                         [("confirmed", []), ("added", [path])])
        self.assertEqual(self.undo(), ["removed", "removed"])

    def test_pair_foreign_or_duplicate_indices_rejected_and_drift_blocks_both(self):
        for change in (dict(grandparentRatingKey="9"), dict(index=2), dict(parentIndex=2),
                       dict(Field=[dict(name="label", locked=True)])):
            _, second, path = self.pair()
            second.update(change)
            self.assertIn(path, self.preview()["holds"])
        _, second, path = self.pair()
        second["Label"].append(dict(tag=p.LABEL, id=7))
        stats = self.preview()["summary"]
        self.assertEqual((stats["eligible_paths"], stats["present_paths"], stats["present_items"]), (1, 0, 1))
        second["guid"] = "changed"
        self.assertEqual(self.run_apply(), ["held"])
        self.assertEqual(self.api.calls, [])

    def test_missing_version_requires_stable_identity_and_real_edit_version(self):
        row, _ = self.add(1, tv=True)
        del row["updatedAt"]
        row["addedAt"] = 22
        plan = self.preview()
        self.assertIsNone(plan["eligible"][0]["updated"])
        row["addedAt"] = 23
        self.assertEqual(self.run_apply(), ["held"])
        row["addedAt"] = 22
        self.assertEqual(self.run_apply(), ["added"])
        self.assertEqual(self.undo(), ["removed"])

    def test_missing_readback_version_is_not_acknowledged_or_replayed(self):
        row, _ = self.add(1, tv=True)
        del row["updatedAt"]
        row["addedAt"] = 22
        self.preview()
        self.api.fault = "no_version"
        with self.assertRaisesRegex(p.Hold, "unconfirmed_label_change"):
            self.run_apply()
        self.assertEqual(self.run_apply(), ["held"])
        self.assertEqual(self.undo(), ["held"])
        self.assertEqual(len(self.api.calls), 1)

    def test_unversioned_observations_never_allow_undo_or_replay(self):
        for rating in (1, 2):
            row, _ = self.add(rating, tv=True)
            del row["updatedAt"]
            row["addedAt"] = 22
        self.preview()
        self.api.fault = "no_version"
        with self.assertRaisesRegex(p.Hold, "unconfirmed_label_change"):
            self.run_apply()
        self.assertEqual(self.run_apply(observe_unversioned=True), ["present", "present"])
        self.assertEqual(self.run_apply(observe_unversioned=True), ["present", "present"])
        self.assertEqual(self.undo(), ["held", "held"])
        row["Label"].clear()
        self.assertEqual(self.run_apply(observe_unversioned=True), ["present", "held"])
        self.assertEqual(len(self.api.calls), 2)

    def test_partial_conflicting_inaccessible_and_locked_never_eligible(self):
        row, _ = self.add(1)
        row["Field"] = [dict(name="label", locked=True)]
        row, _ = self.add(2)
        row["Media"].append(dict(Part=[dict(file="/data/Library/unverified.mp4", size=1)]))
        row, _ = self.add(3)
        row["Media"][0]["Part"][0]["exists"] = False
        row, _ = self.add(4)
        row["Label"].append(dict(tag=p.LABEL.lower(), id=3))
        row, path = self.add(5)
        row["Media"][0]["Part"][0]["size"] = 301
        row, path = self.add(6)
        duplicate = deepcopy(row)
        duplicate["ratingKey"] = "22"
        self.api.rows["22"] = duplicate
        row, path = self.add(7, tv=True)
        self.proofs[path]["kind"] = "movie"
        row, _ = self.add(8)
        del self.api.rows["8"]
        self.assertEqual(self.preview()["summary"]["reasons"], {
            "locked": 1, "unverified_part": 1, "offline": 1, "ambiguous_label": 1,
            "file_mismatch": 1, "ambiguous_path": 1, "wrong_owner": 1, "not_in_plex": 1})
        self.assertEqual(self.run_apply(), [])
        self.assertEqual(self.api.calls, [])

    def test_held_if_file_policy_or_item_changes(self):
        movie, _ = self.add(2)
        self.preview()
        self.assertEqual(self.run_apply(lambda path, proof: False), ["held"])
        movie["updatedAt"] += 1
        self.assertEqual(self.run_apply(), ["held"])
        movie["Label"].append(dict(id=2, tag=p.LABEL))
        self.assertEqual(self.run_apply(), ["present"])
        self.assertEqual(self.undo(), [])
        self.api.machine = "wrong"
        with self.assertRaises(p.Hold):
            self.run_apply()
        self.assertEqual(self.api.calls, [])

    def test_pagination_or_last_second_edit_drift_stops_before_writing(self):
        row, _ = self.add(2)
        request = self.api._request

        def shifted_page(path, method="GET", extra=None):
            response = request(path, method, extra)
            if extra:
                response["offset"] = 1
            return response

        self.api._request = shifted_page
        with self.assertRaisesRegex(p.Hold, "incomplete_listing"):
            self.preview()
        self.api._request = request
        self.preview()

        def concurrent_edit(entry):
            result = p.Plex.detail(self.api, entry)
            row["Field"] = [dict(name="label", locked=True)]
            return result

        self.api.detail = concurrent_edit
        with self.assertRaisesRegex(p.Hold, "metadata_changed_during_check"):
            self.run_apply()
        self.assertEqual(self.api.calls, [])

    def test_lost_acknowledgment_never_retried_or_adopted(self):
        for fault in ("timeout", "ignore", "unrelated_change"):
            with self.subTest(fault=fault):
                self.api = Stub()
                self.journal = self.journal.with_name(fault)
                self.add(1)
                self.preview()
                self.api.fault = fault
                with self.assertRaises((TimeoutError, p.Hold)):
                    self.run_apply()
                self.assertEqual(self.run_apply(), ["held"])
                self.assertEqual(self.undo(), ["held"])
                self.assertEqual(len(self.api.calls), 1)
                self.plan["summary"]["eligible_items"] += 1
                with self.assertRaisesRegex(p.Hold, "different_plan"):
                    self.run_apply()


if __name__ == "__main__":
    unittest.main()
