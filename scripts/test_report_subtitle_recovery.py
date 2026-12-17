#!/usr/bin/env python3
"""Disposable evidence for the read-only subtitle report."""

import hashlib
import json
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import report_subtitle_recovery as report


class RecoveryReportTest(unittest.TestCase):
    def prepare(self, language="es", sdh=False):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        video = self.root / "Private.mkv"
        video.write_bytes(b"video")
        self.sidecar = video.with_suffix(f".{language}" + (".sdh" if sdh else "") + ".srt")
        data = b"1\n00:00:01,000 --> 00:00:02,000\nTest\n"
        self.sidecar.write_bytes(data)
        digest = hashlib.sha256(data).hexdigest()
        now = "2026-12-15T21:08:00Z"
        self.start = report.timestamp(now)
        path, dest = (report.PREFIX + p.name for p in (video, self.sidecar))
        st = report.stamp(video.stat())
        token = ":".join(map(str, (*st[:3], *divmod(st[3], 10**9), *divmod(st[4], 10**9))))
        video_hash = hashlib.sha256(b"video").hexdigest()
        selected = dict(media_file_id="file", catalog_item_id="owner",
                        sha256=video_hash, stat_token=token)
        self.batch = report.selections(json.dumps([selected]))
        detail = dict(file_revision=report.revision(st), missing_languages=[language],
                      media_fingerprint=dict(dev=st[0], ino=st[1], size_bytes=st[2], sha256=video_hash))
        self.job = dict(id="bazarr:fetch:file", media_file_id="file", catalog_item_id="owner",
                        module_id="subtitles", job_kind="subtitle_fetch", status="succeeded",
                        priority=70, dry_run=0, started_at=now, updated_at=now, finished_at=now,
                        lease_owner=None, lease_expires_at=None, detail_json=json.dumps(detail),
                        result_json=json.dumps(dict(acquired=[self.sidecar.name],
                                                  errors=["podnapisi: 429 Private credentials"])))
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.row_factory = sqlite3.Row
        self.db.executescript("""
            CREATE TABLE catalog_items(id,kind,root_path);
            CREATE TABLE media_files(id,catalog_item_id,superseded,path,dev,ino,size_bytes);
            CREATE TABLE media_file_revisions(media_file_id,sha256,stat_token);
            CREATE TABLE subtitle_language_profiles(id,items_json,cutoff_lang,is_default,created_at);
            CREATE TABLE item_subtitle_profiles(catalog_item_id,profile_id,disabled);
            CREATE TABLE kv_settings(key,value_json);
            CREATE TABLE subtitle_history(media_file_id,catalog_item_id,language,provider,
                provider_sub_id,forced,hearing_impaired,action,detail_json,created_at);
            CREATE TABLE subtitle_tracks(id,media_file_id,catalog_item_id,path,language,format,
                forced,hearing_impaired,provider,provider_sub_id,sha256,size_bytes);
            INSERT INTO catalog_items VALUES ('owner','tv','/data/Library');
        """)
        self.set_profile("default", ["en", "es", "ru", "fr"])
        self.db.execute("CREATE TABLE postprocess_jobs AS SELECT "
                        + ",".join(f":{k} AS {k}" for k in self.job), self.job)
        self.db.execute("INSERT INTO media_files VALUES ('file','owner',0,?,?,?,?)", (path, *st[:3]))
        self.db.execute("INSERT INTO media_file_revisions VALUES ('file',?,?)",
                        (bytes.fromhex(video_hash), token))
        tid = "file:" + self.sidecar.name
        self.db.execute("""INSERT INTO subtitle_tracks VALUES
            (?,'file','owner',?,?,'srt',0,?,'gestdown','ref',?,?)""",
            (tid, dest, language, sdh, digest, len(data)))
        self.db.execute("""INSERT INTO subtitle_history VALUES
            ('file','owner',?,'gestdown','ref',0,?,'downloaded',?,?)""",
            (language, sdh, json.dumps({"path": dest}), now))
        self.receipt = dict(job_id=self.job["id"], owner="worker#claim-4", media_file_id="file",
                            catalog_item_id="owner", video_path=path, video_revision=report.revision(st),
                            dest_path=dest, track_id=tid, state="committed", old_existed=False,
                            staged_sha256=digest, dest_revision=report.revision(report.stamp(self.sidecar.stat())),
                            updated_at=now)
        self.db.execute("INSERT INTO kv_settings VALUES (?,?)",
                        ("publication.subtitle.v1." + dest, json.dumps(self.receipt)))

    def set_profile(self, name, languages, **options):
        items = [dict(lang=code, audio_exclude=True, forced=False, hi="exclude") | options
                 for code in languages]
        self.db.execute("DELETE FROM subtitle_language_profiles WHERE id=?", (name,))
        self.db.execute("INSERT INTO subtitle_language_profiles VALUES (?,?,NULL,?,1)",
                        (name, json.dumps(items), name == "default"))

    def read(self, exported=None, allowed=None):
        result = report.report(self.db, self.root, self.batch, self.start, exported,
                               allowed_languages=allowed)
        self.assertNotIn("Private", json.dumps(result))
        return result

    def test_standalone_code_registry_matches_worker_catalog(self):
        path = Path(__file__).resolve().parents[1] / "crates/monarr-postprocess/src/subtitle_languages.rs"
        registry = {}
        for code, aliases in re.findall(r'^    \("([a-z]+)", ".+?", &\[(.*?)\]\),$', path.read_text(), re.M):
            registry[code] = code
            registry.update(dict.fromkeys(re.findall(r'"([a-z]+)"', aliases), code))
        self.assertEqual(report.CODES, registry)

    def test_custom_language_profile_and_explicit_policy_never_broaden_credit(self):
        self.prepare("yue")
        self.assertEqual(self.read(allowed={"yue"})["verified_installs"], 0)
        live = self.read([self.job], allowed=["yue"])
        self.assertEqual(live["files"], {"present_without_receipt": 1})
        self.assertEqual(live["verified_installs"], 0)
        self.db.execute("UPDATE subtitle_language_profiles SET is_default=0")
        self.assertEqual(self.read()["verified_installs"], 0)
        self.set_profile("item", ["zh-yue-HK", "GER-CH-1901", "pt_BR", "fr-FR-u-ca-gregory"])
        self.db.execute("INSERT INTO item_subtitle_profiles VALUES ('owner','item',0)")
        self.assertEqual(self.read()["verified_installs"], 1)
        self.assertEqual(self.read(allowed={"de"})["verified_installs"], 0)
        self.assertEqual(self.read(allowed={"yue", "de"})["verified_installs"], 1)
        self.db.execute("UPDATE item_subtitle_profiles SET disabled=1")
        self.assertEqual(self.read(allowed={"yue"})["verified_installs"], 0)

    def test_custom_policy_rejects_invalid_codes_duplicates_and_ambiguous_profiles(self):
        self.prepare()
        for allowed in ([], "es", ["es", "es"], ["es", "xyz"], ["es", "eng"], ["es", "und"],
                        ["es", "sdh"], ["es", "EN"], ["es", ".*"], ["es", None]):
            with self.subTest(allowed=allowed), self.assertRaises(ValueError):
                self.read(allowed=allowed)
        for slots in (["es", "spa"], ["es", "und"], ["es", "zzz"], ["es", "en--US"], ["es", "fr-x"]):
            self.set_profile("default", slots)
            self.assertEqual(self.read()["verified_installs"], 0)
        for options in (dict(forced=True), dict(audio_exclude=False), dict(hi="only")):
            self.set_profile("default", ["es"], **options)
            self.assertEqual(self.read()["verified_installs"], 0)

    def test_sdh_requires_matching_profile_and_variant_evidence(self):
        self.prepare("hi", sdh=True)
        self.set_profile("default", ["hi"])
        self.assertEqual(self.read()["verified_installs"], 0)
        self.set_profile("default", ["hin"], hi="only")
        self.assertEqual(self.read()["verified_installs"], 1)
        self.db.execute("UPDATE subtitle_tracks SET hearing_impaired=0")
        self.assertEqual(self.read()["verified_installs"], 0)

    def test_distinguishes_partial_install_from_live_reports(self):
        self.prepare()
        result = self.read()
        self.assertEqual(result["verified_acquisitions"], 1)
        self.assertEqual(result["jobs"], {"acquired_with_errors": 1})
        self.assertEqual(result["diagnostics"], {"rate_limit": 1})
        live = self.read([self.job])
        self.assertEqual(live["verified_installs"], 0)
        self.assertEqual(live["files"], {"present_without_receipt": 1})
        self.assertEqual(self.read([])["jobs"], {"not_observed": 1})

    def test_french_download_after_profile_change_needs_evaluation_and_receipt(self):
        self.prepare("fr")
        self.assertEqual(self.read()["verified_installs"], 1)
        detail = json.loads(self.job["detail_json"]) | {"missing_languages": ["es", "ru"]}
        self.db.execute("UPDATE postprocess_jobs SET detail_json=?", (json.dumps(detail),))
        self.assertEqual(self.read()["files"], {"unverified": 1})
        result = json.loads(self.job["result_json"]) | {"evaluated_languages": ["es", "ru", "fr"]}
        self.db.execute("UPDATE postprocess_jobs SET result_json=?", (json.dumps(result),))
        self.assertEqual(self.read()["verified_acquisitions"], 1)
        live = self.read([self.job | dict(detail_json=detail, result_json=result)])
        self.assertEqual(live["files"], {"present_without_receipt": 1})
        self.assertEqual(live["verified_installs"], 0)
        self.db.execute("DELETE FROM kv_settings")
        self.assertEqual(self.read()["verified_installs"], 0)

    def test_evaluated_languages_are_strict_and_override_stale_job_languages(self):
        self.prepare()
        result = json.loads(self.job["result_json"])
        for languages in (None, "es", [], ["es", "es"], ["es", "de"], ["es", "FRA"], ["fr"]):
            with self.subTest(languages=languages):
                updated = result | {"evaluated_languages": languages}
                self.db.execute("UPDATE postprocess_jobs SET result_json=?", (json.dumps(updated),))
                self.assertEqual(self.read()["verified_installs"], 0)

    def test_changed_bytes_or_missing_proof_never_count(self):
        self.prepare()
        for change in ({"state": "held"}, {"track_id": "other"}, {"catalog_item_id": "other"}):
            self.db.execute("UPDATE kv_settings SET value_json=?", (json.dumps(self.receipt | change),))
            self.assertEqual(self.read()["verified_installs"], 0)
        self.sidecar.write_bytes(b"X" * self.sidecar.stat().st_size)
        self.receipt["dest_revision"] = report.revision(report.stamp(self.sidecar.stat()))
        self.db.execute("UPDATE kv_settings SET value_json=?", (json.dumps(self.receipt),))
        self.assertEqual(self.read()["verified_installs"], 0)
        self.sidecar.unlink()
        self.sidecar.symlink_to(self.root / "Private.mkv")
        self.assertEqual(self.read([self.job])["files"], {"unverified": 1})

    def test_successful_job_is_not_necessarily_an_acquisition(self):
        self.prepare()
        for outcome, expected in [
            (dict(acquired=0, status="all_slots_satisfied"), "worker_reports_covered"),
            (dict(acquired=[], errors=[]), "no_acquisition_search_unconfirmed"),
            (dict(skipped="auto_live_disabled"), "auto_live_disabled"),
            (dict(acquired=[], errors=["Private failure"]), "errors_without_install"),
        ]:
            self.db.execute("UPDATE postprocess_jobs SET result_json=?", (json.dumps(outcome),))
            result = self.read()
            self.assertEqual(result["jobs"], {expected: 1})
            self.assertEqual(result["verified_installs"], 0)


if __name__ == "__main__":
    unittest.main()
