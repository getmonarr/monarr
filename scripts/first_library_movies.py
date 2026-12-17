"""Reusable native movie scheduled grab helper for verify_first_library.py."""

import json
import tempfile
import threading
import tomllib
import unittest
from pathlib import Path


_ALLOWLISTED_WANTED_OUTCOMES = ("preview", "grabbed", "no_match", "held")


def _safe_reason_id(reason):
    """Return a safe scalar reason identifier without URLs, paths, or raw replies."""
    if not isinstance(reason, str):
        return "unknown"
    cleaned = reason.strip()
    if cleaned and all(ch.isalnum() or ch in ("_", "-") for ch in cleaned):
        return cleaned
    return "non_scalar_reason"


def _wanted_search_diagnostics(stage, key, resp):
    """Build bounded, sanitized scalar diagnostics for a wanted/cutoff/search response."""
    if not isinstance(resp, dict):
        return {
            "stage": _safe_reason_id(stage),
            "key": _safe_reason_id(key),
            "non_dict": True,
        }
    items = resp.get("items")
    if not isinstance(items, list):
        items = []
    outcome_counts = {name: 0 for name in _ALLOWLISTED_WANTED_OUTCOMES}
    unexpected_outcomes = 0
    seen_targets = set()
    duplicate_targets = 0
    non_dict_items = 0
    for entry in items:
        if not isinstance(entry, dict):
            non_dict_items += 1
            continue
        outcome = entry.get("outcome")
        if outcome in outcome_counts:
            outcome_counts[outcome] += 1
        else:
            unexpected_outcomes += 1
        target = (entry.get("catalog_item_id"), entry.get("node_id"))
        if target in seen_targets:
            duplicate_targets += 1
        else:
            seen_targets.add(target)
    rev = resp.get("selection_revision")
    valid_rev = (
        isinstance(rev, str)
        and len(rev) == 64
        and all(ch in "0123456789abcdef" for ch in rev)
    )
    return {
        "stage": _safe_reason_id(stage),
        "key": _safe_reason_id(key),
        "count": resp.get("count") if isinstance(resp.get("count"), int) else -1,
        "items_len": len(items),
        "has_more": bool(resp.get("has_more")),
        "has_next_after": resp.get("next_after") is not None,
        "has_selection_revision": "selection_revision" in resp,
        "valid_selection_revision": valid_rev,
        "outcomes": outcome_counts,
        "unexpected_outcomes": unexpected_outcomes,
        "duplicate_targets": duplicate_targets,
        "non_dict_items": non_dict_items,
    }


def _assert_wanted_search_response(
    stage,
    key,
    resp,
    film,
    *,
    preview_only,
    allowed_outcomes,
    allow_empty=False,
):
    """Validate wanted/cutoff/search response shape, optional selection_revision, and outcomes."""
    try:
        assert isinstance(resp, dict)
        expected_keys = {
            "kind",
            "cutoff",
            "preview_only",
            "count",
            "has_more",
            "next_after",
            "items",
        }
        actual_keys = set(resp.keys())
        if "selection_revision" in actual_keys:
            rev = resp["selection_revision"]
            assert isinstance(rev, str) and len(rev) == 64 and all(
                ch in "0123456789abcdef" for ch in rev
            )
            actual_keys.remove("selection_revision")
        assert actual_keys == expected_keys
        assert resp["kind"] == "movie"
        assert resp["cutoff"] is True
        assert resp["preview_only"] is preview_only
        assert resp["has_more"] is False
        assert resp["next_after"] is None
        items = resp["items"]
        assert isinstance(items, list)
        assert resp["count"] == len(items)
        if allow_empty and not items:
            return
        assert len(items) == 1
        entry = items[0]
        assert isinstance(entry, dict)
        assert set(entry.keys()) == {"catalog_item_id", "node_id", "outcome"}
        assert entry["catalog_item_id"] == film
        assert entry["node_id"] is None
        assert entry["outcome"] in allowed_outcomes
    except AssertionError:
        print(
            "movie_wanted_search_failure",
            json.dumps(_wanted_search_diagnostics(stage, key, resp), sort_keys=True),
            flush=True,
        )
        raise


def _print_scheduled_preview_diagnostics(key, report, preview):
    """Print safe scalar scheduled preview diagnostics before assertions."""
    results = report.get("results") or []
    permitted_count = sum(
        1 for r in results if r.get("approved") and not r.get("temporarily_rejected")
    )
    skipped_rows = preview.get("skipped") or []
    skipped_reasons = [
        _safe_reason_id(entry.get("reason"))
        for entry in skipped_rows
        if isinstance(entry, dict)
    ]
    print(
        "movie_scheduled_preview",
        key,
        "interactive_total", len(results),
        "interactive_permitted", permitted_count,
        "interactive_errors", len(report.get("errors") or {}),
        "rss_candidates", preview.get("rss_candidates", 0),
        "monitored", preview.get("monitored_movies", 0),
        "matched", preview.get("matched_movies", 0),
        "would_grab", len(preview.get("would_grab") or []),
        "grabbed", len(preview.get("grabbed") or []),
        "skipped", len(skipped_rows),
        "skipped_reasons", skipped_reasons,
        "preview_errors", len(preview.get("errors") or {}),
        flush=True,
    )


def _normalize_qb_torrents(rows):
    """Project qBittorrent torrents/info rows onto stable allowlisted fields."""
    normalized = [
        {
            "hash": row["hash"],
            "name": row.get("name", ""),
            "size": row.get("size", 0),
            "category": row.get("category", ""),
            "save_path": row.get("save_path", ""),
            "state": row.get("state", ""),
            "tags": sorted(
                tag.strip()
                for tag in str(row.get("tags", "")).split(",")
                if tag.strip()
            ),
            "progress": row.get("progress", 0),
        }
        for row in rows
    ]
    normalized.sort(key=lambda r: (r["hash"], r["name"], r["category"], r["save_path"]))
    return normalized


def _wait_stage(wait, stage_ref, fn, seconds=120):
    """Poll fn until truthy, printing only a fixed stage label on timeout."""
    try:
        return wait(fn, seconds=seconds)
    except TimeoutError:
        print("TIMEOUT", stage_ref[0], flush=True)
        raise


def assert_movie_scheduled_config(enabled, canary_ids, pinned=True, config_path="/work/monarr.toml"):
    """Verify disposable monarr.toml movie automation settings."""
    cfg_path = Path(config_path)
    assert cfg_path.is_file() and not cfg_path.is_symlink()
    cfg = tomllib.loads(cfg_path.read_bytes().decode())
    assert cfg["modules"]["bt_external"] is True
    assert cfg["modules"]["media_movies"] is True

    media = cfg["media"]
    assert media["movie_root"] == "/jobs/movies"
    assert media.get("movie_download_category", "movies") == "movies"
    assert media["auto_import_on_complete"] is True
    if pinned:
        assert media.get("movie_torrent_instance") == "origin"
    else:
        assert "movie_torrent_instance" not in media
    assert media["movie_automation_enabled"] is enabled
    if enabled:
        assert media["movie_automation_dry_run"] is False
        assert media["movie_canary_item_ids"] == list(canary_ids)
        assert media["rss_sync_interval_secs"] == 60
    else:
        assert not media.get("movie_canary_item_ids")


def assert_movie_scheduled_preview(
    ctx,
    film,
    key,
    report,
    preview,
    expected_adds=None,
    expected_gets=None,
    expected_lost=None,
):
    """Verify dry-run movies/rss-sync matches the top permitted interactive candidate."""
    assert not report["errors"]
    permitted = [
        r for r in report["results"]
        if r.get("approved") and not r.get("temporarily_rejected")
    ]
    assert permitted, f"no permitted interactive candidates for {key}"
    top = permitted[0]
    assert top["candidate"]["title"] == ctx["titles"][key]
    assert top["title_matched"] and top["candidate"]["protocol"] == "torrent"
    revision = top["policy_revision"]
    assert len(revision) == 64 and all(ch in "0123456789abcdef" for ch in revision)
    if film in ctx["policy_revisions"]:
        assert ctx["policy_revisions"][film] == revision

    assert preview["dry_run"] is True
    assert preview["grabbed"] == []
    assert not preview["errors"]
    assert not preview.get("skipped")
    assert preview["monitored_movies"] == 1
    assert preview["matched_movies"] == 1
    assert len(preview["would_grab"]) == 1
    entry = preview["would_grab"][0]
    assert entry["catalog_item_id"] == film
    assert entry["title"] == "Glass Harbor"
    assert entry["release_title"] == top["candidate"]["title"] == ctx["titles"][key]
    assert entry["indexer_id"] == "fixture"
    assert entry["quality"] == top["quality_label"]
    assert entry["custom_format_score"] == top["custom_format_score"]
    assert entry["policy_revision"] == revision

    if expected_adds is not None:
        assert ctx["adds"] == expected_adds
    if expected_gets is not None:
        assert ctx["gets"] == expected_gets
    if expected_lost is None:
        assert not ctx["lost"].is_set()
    else:
        assert ctx["lost"].is_set() is expected_lost
    assert ctx["stopped_mirror"]()
    return top, revision


def run_movie_scheduled_grab(
    ctx,
    film,
    key="uhd",
    expected_deliveries=None,
    expected_active=None,
    timeout=120,
):
    """Exercise native movie dry-run preview and scheduled grab before restart/recovery checks."""
    api = ctx["api"]
    wait = ctx["wait"]
    boot = ctx["boot"]
    stop = ctx["stop"]
    query = ctx["query"]
    q = ctx["q"]
    owner = ctx["owner"]
    mirror = ctx["mirror"]
    configure = ctx["configure"]
    docs = ctx["docs"]
    adds = ctx["adds"]
    gets = ctx["gets"]
    lost = ctx["lost"]
    stopped_mirror = ctx["stopped_mirror"]
    set_phase = ctx.get("set_phase")
    config_path = ctx.get("config_path", "/work/monarr.toml")

    wanted_backlog = bool(ctx.get("wanted_backlog"))
    assert lost.is_set()
    adds_before = list(adds)
    gets_before = list(gets)
    assert key not in adds_before
    assert key not in gets_before
    target_hash = docs[key][1]
    owner_torrents_before = _normalize_qb_torrents(json.loads(q(owner, "torrents/info")))
    mirror_torrents_before = _normalize_qb_torrents(json.loads(q(mirror, "torrents/info")))
    assert all(r["hash"] != target_hash for r in owner_torrents_before)
    assert all(r["hash"] != target_hash for r in mirror_torrents_before)
    assert not query("SELECT 1 FROM torrent_attempts WHERE info_hash=?", (target_hash,))
    assert not query("SELECT 1 FROM transfer_bindings WHERE info_hash=?", (target_hash,))
    assert not query("SELECT 1 FROM grab_history WHERE info_hash=?", (target_hash,))
    attempts_before = query("SELECT COUNT(*) FROM torrent_attempts")[0][0]
    bindings_before = query("SELECT COUNT(*) FROM transfer_bindings")[0][0]
    history_before = query("SELECT COUNT(*) FROM grab_history")[0][0]

    if set_phase:
        set_phase(f"movie {key} scheduled preview")
    daemon = boot()
    try:
        report = api(
            f"library/{film}/interactive-search",
            dict(user_invoked=True, include_youtube=False),
        )
        preview = api("movies/rss-sync?dry_run=true", {})
        _print_scheduled_preview_diagnostics(key, report, preview)
        top, revision = assert_movie_scheduled_preview(
            ctx,
            film,
            key,
            report,
            preview,
            expected_adds=adds_before,
            expected_gets=gets_before,
            expected_lost=True,
        )
        if wanted_backlog:
            cutoff_listing = api("wanted/cutoff?kind=movie")
            assert cutoff_listing.get("count") == len(cutoff_listing.get("items") or [])
            assert any(
                r.get("catalog_item_id") == film and r.get("kind") == "movie"
                for r in (cutoff_listing.get("items") or [])
            )
            wanted_preview = api("wanted/cutoff/search", {"kind": "movie"})
            _assert_wanted_search_response(
                "wanted_preview",
                key,
                wanted_preview,
                film,
                preview_only=True,
                allowed_outcomes=("preview",),
            )
            assert adds == adds_before
            assert gets == gets_before
            assert lost.is_set()
            assert stopped_mirror()
        assert _normalize_qb_torrents(json.loads(q(owner, "torrents/info"))) == owner_torrents_before
        assert _normalize_qb_torrents(json.loads(q(mirror, "torrents/info"))) == mirror_torrents_before
    finally:
        stop(daemon)

    assert lost.is_set()
    assert query("SELECT COUNT(*) FROM torrent_attempts")[0][0] == attempts_before
    assert query("SELECT COUNT(*) FROM transfer_bindings")[0][0] == bindings_before
    assert query("SELECT COUNT(*) FROM grab_history")[0][0] == history_before
    assert ctx["policy_revisions"].setdefault(film, revision) == revision
    ctx["scores"][key] = top["custom_format_score"]
    ctx["qualities"][key] = top["quality"]

    if set_phase:
        set_phase(f"movie {key} scheduled grab")
    configure(movie_automation=True, movie_canary_ids=[film], movie_torrent_instance="origin")
    assert_movie_scheduled_config(True, [film], pinned=True, config_path=config_path)

    daemon = boot()
    try:
        def scheduled_add_ready():
            if adds != adds_before + [key] or gets != gets_before + [key]:
                return False
            rows = [r for r in json.loads(q(owner, "torrents/info")) if r["hash"] == target_hash]
            return len(rows) == 1 and rows[0]["category"] == "movies"

        if wanted_backlog:
            assert adds == adds_before
            assert gets == gets_before
            assert _normalize_qb_torrents(json.loads(q(owner, "torrents/info"))) == owner_torrents_before
            assert _normalize_qb_torrents(json.loads(q(mirror, "torrents/info"))) == mirror_torrents_before
            pre_exec = api("wanted/cutoff/search", {"kind": "movie", "limit": 1})
            wanted_exec = api(
                "wanted/cutoff/search",
                {
                    "kind": "movie",
                    "limit": 1,
                    "preview_only": False,
                    "expected_selection_revision": pre_exec["selection_revision"],
                },
            )
            _assert_wanted_search_response(
                "wanted_exec",
                key,
                wanted_exec,
                film,
                preview_only=False,
                allowed_outcomes=("grabbed",),
            )
            _wait_stage(wait, [f"wanted_movie_{key}_add"], scheduled_add_ready, seconds=timeout)
            pre_repeat = api("wanted/cutoff/search", {"kind": "movie", "limit": 1})
            wanted_repeat = api(
                "wanted/cutoff/search",
                {
                    "kind": "movie",
                    "limit": 1,
                    "preview_only": False,
                    "expected_selection_revision": pre_repeat["selection_revision"],
                },
            )
            _assert_wanted_search_response(
                "wanted_repeat",
                key,
                wanted_repeat,
                film,
                preview_only=False,
                allowed_outcomes=("held", "no_match"),
                allow_empty=True,
            )
            assert adds == adds_before + [key]
            assert gets == gets_before + [key]
            assert len(json.loads(q(owner, "torrents/info"))) == len(owner_torrents_before) + 1
            assert len(json.loads(q(mirror, "torrents/info"))) == len(mirror_torrents_before)
        else:
            _wait_stage(wait, [f"scheduled_movie_{key}_add"], scheduled_add_ready, seconds=timeout)
        if expected_deliveries is not None:
            ctx["wait_for_delivery"](expected_deliveries)
    finally:
        stop(daemon)

    configure(movie_automation=False, movie_canary_ids=[], movie_torrent_instance="origin")
    assert_movie_scheduled_config(False, [], pinned=True, config_path=config_path)

    assert adds == adds_before + [key]
    assert gets == gets_before + [key]
    assert lost.is_set()
    assert stopped_mirror()
    mirror_torrents_after = _normalize_qb_torrents(json.loads(q(mirror, "torrents/info")))
    assert mirror_torrents_after == mirror_torrents_before
    owner_torrents_after = _normalize_qb_torrents(json.loads(q(owner, "torrents/info")))
    assert len(owner_torrents_after) == len(owner_torrents_before) + 1
    assert [r for r in owner_torrents_after if r["hash"] != target_hash] == owner_torrents_before
    added_rows = [r for r in owner_torrents_after if r["hash"] == target_hash]
    assert len(added_rows) == 1
    assert added_rows[0]["category"] == "movies"
    assert added_rows[0]["save_path"] == "/jobs/source"
    if expected_deliveries is not None:
        assert added_rows[0]["progress"] == 1
    assert query("SELECT COUNT(*) FROM torrent_attempts")[0][0] == attempts_before + 1
    assert query(
        """SELECT instance_id, explicit_owner, accepted_at IS NOT NULL, ended_at
           FROM torrent_attempts WHERE driver='qbittorrent' AND info_hash=?""",
        (target_hash,),
    ) == [("origin", 1, 1, None)]
    assert query("SELECT COUNT(*) FROM grab_history")[0][0] == history_before + 1
    assert query(
        """SELECT catalog_item_id, release_title, indexer_id, outcome
           FROM grab_history WHERE info_hash=?""",
        (target_hash,),
    ) == [(film, ctx["titles"][key], "fixture", "snatched")]
    if expected_active is not None and ctx.get("active"):
        assert len(ctx["active"]()) == expected_active
    if expected_deliveries is not None and ctx.get("requests"):
        assert ctx["requests"]()[key] == "available"
    mode_label = "wanted_backlog cutoff search" if wanted_backlog else "scheduled grab"
    print(f"PASS native movie {mode_label} for {key} on origin without mirror writes", flush=True)


class MovieScheduledHelperTests(unittest.TestCase):
    """Focused adversarial checks for movie scheduled preview and config assertions."""

    def test_preview_rejects_unmatched_ranking(self):
        rev = "a" * 64
        titles = {
            "hd": "Glass.Harbor.2023.1080p.WEB-DL-GRP",
            "uhd": "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX-GRP",
        }
        ctx = {
            "titles": titles,
            "policy_revisions": {},
            "adds": [],
            "gets": [],
            "lost": type("Event", (), {"is_set": staticmethod(lambda: False)})(),
            "stopped_mirror": lambda: True,
        }
        report = {
            "errors": {},
            "results": [
                {
                    "approved": True,
                    "temporarily_rejected": False,
                    "title_matched": True,
                    "policy_revision": rev,
                    "quality": {"quality": "remux2160p"},
                    "quality_label": "Remux-2160p",
                    "custom_format_score": 50,
                    "candidate": {"title": titles["uhd"], "protocol": "torrent"},
                },
            ],
        }
        preview = {
            "dry_run": True,
            "monitored_movies": 1,
            "matched_movies": 1,
            "would_grab": [
                {
                    "catalog_item_id": "film-1",
                    "title": "Glass Harbor",
                    "release_title": titles["hd"],
                    "indexer_id": "fixture",
                    "quality": "Remux-2160p",
                    "custom_format_score": 50,
                    "policy_revision": rev,
                }
            ],
            "grabbed": [],
            "skipped": [],
            "errors": {},
        }
        with self.assertRaises(AssertionError):
            assert_movie_scheduled_preview(ctx, "film-1", "uhd", report, preview)

    def test_config_rejects_unpinned_instance(self):
        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "monarr.toml"
            cfg_path.write_text(
                '[modules]\nbt_external=true\nmedia_movies=true\n'
                '[media]\nmovie_root="/jobs/movies"\nauto_import_on_complete=true\n'
                'movie_automation_enabled=true\nmovie_automation_dry_run=false\n'
                'movie_canary_item_ids=["film-1"]\nrss_sync_interval_secs=60\n'
            )
            with self.assertRaises(AssertionError):
                assert_movie_scheduled_config(True, ["film-1"], pinned=True, config_path=str(cfg_path))

    def test_normalize_qb_torrents_ignores_volatile_fields(self):
        before = [
            {
                "hash": "abc123",
                "name": "Movie.mkv",
                "size": 1024,
                "category": "movies",
                "save_path": "/jobs/source",
                "state": "stalledUP",
                "tags": "monarr-1, hd",
                "progress": 1,
                "time_active": 10,
                "seeding_time": 5,
                "last_activity": 1700000000,
                "upspeed": 0,
            }
        ]
        after_volatile = [
            {
                "hash": "abc123",
                "name": "Movie.mkv",
                "size": 1024,
                "category": "movies",
                "save_path": "/jobs/source",
                "state": "stalledUP",
                "tags": "hd, monarr-1",
                "progress": 1,
                "time_active": 42,
                "seeding_time": 37,
                "last_activity": 1700000032,
                "upspeed": 128,
            }
        ]
        self.assertEqual(_normalize_qb_torrents(before), _normalize_qb_torrents(after_volatile))
        changed = [dict(after_volatile[0], category="tv")]
        self.assertNotEqual(_normalize_qb_torrents(before), _normalize_qb_torrents(changed))

    def test_safe_reason_id_redacts_non_scalar_values(self):
        self.assertEqual(_safe_reason_id("no_approved_candidate"), "no_approved_candidate")
        self.assertEqual(_safe_reason_id("not_yet_available"), "not_yet_available")
        self.assertEqual(_safe_reason_id("http://127.0.0.1:19099/secret"), "non_scalar_reason")
        self.assertEqual(_safe_reason_id("/jobs/source/file.mkv"), "non_scalar_reason")
        self.assertEqual(_safe_reason_id(None), "unknown")

    def test_run_movie_scheduled_grab_preserves_prior_lost_pack_flag(self):
        rev = "b" * 64
        titles = {
            "hd": "Glass.Harbor.2023.1080p.WEB-DL-GRP",
            "uhd": "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX-GRP",
        }
        docs = {
            "pack": (b"pack", "1" * 40),
            "hd": (b"hd", "2" * 40),
            "uhd": (b"uhd", "3" * 40),
        }
        adds = ["pack", "hd"]
        gets = ["pack", "hd"]
        lost = threading.Event()
        lost.set()
        owner_rows = [
            {
                "hash": docs["pack"][1],
                "name": "Night.Ferry.S01",
                "size": 100,
                "category": "tv",
                "save_path": "/jobs/source",
                "state": "stalledUP",
                "tags": "monarr-1",
                "progress": 1,
            },
            {
                "hash": docs["hd"][1],
                "name": titles["hd"] + ".mkv",
                "size": 200,
                "category": "movies",
                "save_path": "/jobs/source",
                "state": "stalledUP",
                "tags": "monarr-2",
                "progress": 1,
            },
        ]
        mirror_rows = [
            {
                "hash": docs["pack"][1],
                "name": "Night.Ferry.S01",
                "size": 100,
                "category": "tv",
                "save_path": "/jobs/mirror",
                "state": "stoppedUP",
                "tags": "",
                "progress": 1,
            }
        ]
        attempts = [1, 2]
        uhd_attempted = [False]
        request_state = {"hd": "available", "uhd": "approved"}

        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "monarr.toml"

            def configure(movie_automation=False, movie_canary_ids=(), movie_torrent_instance=None):
                sched = ""
                if movie_automation:
                    sched = (
                        "movie_automation_dry_run=false\n"
                        f"movie_canary_item_ids={json.dumps(list(movie_canary_ids))}\n"
                        "rss_sync_interval_secs=60\n"
                    )
                inst = f'movie_torrent_instance="{movie_torrent_instance}"\n' if movie_torrent_instance else ""
                cfg_path.write_text(
                    '[modules]\nbt_external=true\nmedia_movies=true\n'
                    '[media]\nmovie_root="/jobs/movies"\nauto_import_on_complete=true\n'
                    f'{inst}movie_automation_enabled={str(movie_automation).lower()}\n{sched}'
                )

            def api(path, obj=None):
                if path == "library/film-1/interactive-search":
                    return {
                        "errors": {},
                        "results": [
                            {
                                "approved": True,
                                "temporarily_rejected": False,
                                "title_matched": True,
                                "policy_revision": rev,
                                "quality": {"quality": "remux2160p"},
                                "quality_label": "Remux-2160p",
                                "custom_format_score": 50,
                                "candidate": {"title": titles["uhd"], "protocol": "torrent"},
                            }
                        ],
                    }
                if path == "movies/rss-sync?dry_run=true":
                    return {
                        "dry_run": True,
                        "monitored_movies": 1,
                        "matched_movies": 1,
                        "would_grab": [
                            {
                                "catalog_item_id": "film-1",
                                "title": "Glass Harbor",
                                "release_title": titles["uhd"],
                                "indexer_id": "fixture",
                                "quality": "Remux-2160p",
                                "custom_format_score": 50,
                                "policy_revision": rev,
                            }
                        ],
                        "grabbed": [],
                        "skipped": [],
                        "errors": {},
                    }
                raise AssertionError(f"unexpected api call: {path}")

            def query(sql, params=()):
                if "info_hash=?" in sql and "torrent_attempts" in sql and "instance_id" in sql:
                    return [("origin", 1, 1, None)] if uhd_attempted[0] else []
                if "info_hash=?" in sql and "grab_history" in sql:
                    return [("film-1", titles["uhd"], "fixture", "snatched")] if uhd_attempted[0] else []
                if "info_hash=?" in sql:
                    return []
                if "COUNT(*) FROM torrent_attempts" in sql:
                    return [(len(attempts) + (1 if uhd_attempted[0] else 0),)]
                if "COUNT(*) FROM transfer_bindings" in sql:
                    return [(2,)]
                if "COUNT(*) FROM grab_history" in sql:
                    return [(2 + (1 if uhd_attempted[0] else 0),)]
                raise AssertionError(f"unexpected query: {sql}")

            def q(port, endpoint):
                self.assertEqual(endpoint, "torrents/info")
                if port == 9099:
                    return json.dumps(owner_rows).encode()
                if port == 9098:
                    return json.dumps(mirror_rows).encode()
                raise AssertionError(f"unexpected port: {port}")

            def wait(fn, seconds=120):
                adds.append("uhd")
                gets.append("uhd")
                owner_rows.append(
                    {
                        "hash": docs["uhd"][1],
                        "name": titles["uhd"] + ".mkv",
                        "size": 300,
                        "category": "movies",
                        "save_path": "/jobs/source",
                        "state": "stalledUP",
                        "tags": "monarr-3",
                        "progress": 1,
                    }
                )
                uhd_attempted[0] = True
                self.assertTrue(fn())

            def wait_for_delivery(count):
                self.assertEqual(count, 4)
                request_state["uhd"] = "available"

            ctx = {
                "api": api,
                "wait": wait,
                "boot": lambda: "daemon",
                "stop": lambda d: None,
                "query": query,
                "q": q,
                "owner": 9099,
                "mirror": 9098,
                "configure": configure,
                "docs": docs,
                "adds": adds,
                "gets": gets,
                "lost": lost,
                "stopped_mirror": lambda: True,
                "policy_revisions": {},
                "scores": {},
                "qualities": {},
                "titles": titles,
                "wait_for_delivery": wait_for_delivery,
                "active": lambda: [("1", "a"), ("2", "b"), ("3", "c"), ("4", "d")],
                "requests": lambda: dict(request_state),
                "config_path": str(cfg_path),
            }
            run_movie_scheduled_grab(
                ctx,
                "film-1",
                key="uhd",
                expected_deliveries=4,
                expected_active=4,
            )
            self.assertTrue(lost.is_set())
            self.assertEqual(adds, ["pack", "hd", "uhd"])
            self.assertEqual(gets, ["pack", "hd", "uhd"])

            lost.clear()
            with self.assertRaises(AssertionError):
                run_movie_scheduled_grab(
                    ctx,
                    "film-1",
                    key="uhd",
                    expected_deliveries=4,
                    expected_active=4,
                )

    def _run_wanted_backlog_case(
        self,
        *,
        below_cutoff=True,
        simulate_race=False,
        live_outcome="grabbed",
        repeat_outcome="no_match",
        selection_revision="d" * 64,
        extra_repeat_items=(),
        extra_repeat_fetch=False,
    ):
        rev = "c" * 64
        titles = {
            "hd": "Glass.Harbor.2023.1080p.WEB-DL-GRP",
            "uhd": "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX-GRP",
        }
        docs = {
            "pack": (b"pack", "1" * 40),
            "hd": (b"hd", "2" * 40),
            "uhd": (b"uhd", "3" * 40),
        }
        adds = ["pack", "hd"]
        gets = ["pack", "hd"]
        lost = threading.Event()
        lost.set()
        owner_rows = [
            {
                "hash": docs["pack"][1],
                "name": "Night.Ferry.S01",
                "size": 100,
                "category": "tv",
                "save_path": "/jobs/source",
                "state": "stalledUP",
                "tags": "monarr-1",
                "progress": 1,
            },
            {
                "hash": docs["hd"][1],
                "name": titles["hd"] + ".mkv",
                "size": 200,
                "category": "movies",
                "save_path": "/jobs/source",
                "state": "stalledUP",
                "tags": "monarr-2",
                "progress": 1,
            },
        ]
        mirror_rows = [
            {
                "hash": docs["pack"][1],
                "name": "Night.Ferry.S01",
                "size": 100,
                "category": "tv",
                "save_path": "/jobs/mirror",
                "state": "stoppedUP",
                "tags": "",
                "progress": 1,
            }
        ]
        uhd_attempted = [False]
        request_state = {"hd": "available", "uhd": "approved"}
        live_calls = []
        preview_calls = []
        automation_enabled = [False]

        def record_uhd_grab():
            adds.append("uhd")
            gets.append("uhd")
            owner_rows.append(
                {
                    "hash": docs["uhd"][1],
                    "name": titles["uhd"] + ".mkv",
                    "size": 300,
                    "category": "movies",
                    "save_path": "/jobs/source",
                    "state": "stalledUP",
                    "tags": "monarr-3",
                    "progress": 1,
                }
            )
            uhd_attempted[0] = True

        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "monarr.toml"

            def configure(movie_automation=False, movie_canary_ids=(), movie_torrent_instance=None):
                automation_enabled[0] = movie_automation
                sched = ""
                if movie_automation:
                    sched = (
                        "movie_automation_dry_run=false\n"
                        f"movie_canary_item_ids={json.dumps(list(movie_canary_ids))}\n"
                        "rss_sync_interval_secs=60\n"
                    )
                inst = f'movie_torrent_instance="{movie_torrent_instance}"\n' if movie_torrent_instance else ""
                cfg_path.write_text(
                    '[modules]\nbt_external=true\nmedia_movies=true\n'
                    '[media]\nmovie_root="/jobs/movies"\nauto_import_on_complete=true\n'
                    f'{inst}movie_automation_enabled={str(movie_automation).lower()}\n{sched}'
                )

            def boot():
                if simulate_race and automation_enabled[0]:
                    record_uhd_grab()
                return "daemon"

            def api(path, obj=None):
                if path == "library/film-1/interactive-search":
                    return {
                        "errors": {},
                        "results": [
                            {
                                "approved": True,
                                "temporarily_rejected": False,
                                "title_matched": True,
                                "policy_revision": rev,
                                "quality": {"quality": "remux2160p"},
                                "quality_label": "Remux-2160p",
                                "custom_format_score": 50,
                                "candidate": {"title": titles["uhd"], "protocol": "torrent"},
                            }
                        ],
                    }
                if path == "movies/rss-sync?dry_run=true":
                    return {
                        "dry_run": True,
                        "monitored_movies": 1,
                        "matched_movies": 1,
                        "would_grab": [
                            {
                                "catalog_item_id": "film-1",
                                "title": "Glass Harbor",
                                "release_title": titles["uhd"],
                                "indexer_id": "fixture",
                                "quality": "Remux-2160p",
                                "custom_format_score": 50,
                                "policy_revision": rev,
                            }
                        ],
                        "grabbed": [],
                        "skipped": [],
                        "errors": {},
                    }
                if path == "wanted/cutoff?kind=movie":
                    if not below_cutoff:
                        return {"count": 0, "items": []}
                    return {
                        "count": 1,
                        "items": [
                            {
                                "catalog_item_id": "film-1",
                                "kind": "movie",
                                "title": "Glass Harbor",
                                "year": 2023,
                                "quality_profile": "uhd-remux",
                                "current_quality": "WEBDL-1080p",
                            }
                        ],
                    }
                if path == "wanted/cutoff/search":
                    def _with_rev(payload):
                        if selection_revision is not None:
                            payload["selection_revision"] = selection_revision
                        return payload

                    if obj == {"kind": "movie"}:
                        preview_calls.append(obj)
                        return _with_rev({
                            "kind": "movie",
                            "cutoff": True,
                            "preview_only": True,
                            "count": 1,
                            "has_more": False,
                            "next_after": None,
                            "items": [
                                {
                                    "catalog_item_id": "film-1",
                                    "node_id": None,
                                    "outcome": "preview",
                                }
                            ],
                        })
                    if obj == {"kind": "movie", "limit": 1, "preview_only": False}:
                        live_calls.append(obj)
                        if len(live_calls) == 1:
                            if live_outcome == "grabbed":
                                record_uhd_grab()
                            return _with_rev({
                                "kind": "movie",
                                "cutoff": True,
                                "preview_only": False,
                                "count": 1,
                                "has_more": False,
                                "next_after": None,
                                "items": [
                                    {
                                        "catalog_item_id": "film-1",
                                        "node_id": None,
                                        "outcome": live_outcome,
                                    }
                                ],
                            })
                        if extra_repeat_fetch:
                            gets.append("uhd")
                        repeat_items = [
                            {
                                "catalog_item_id": "film-1",
                                "node_id": None,
                                "outcome": repeat_outcome,
                            },
                            *extra_repeat_items,
                        ]
                        return _with_rev({
                            "kind": "movie",
                            "cutoff": True,
                            "preview_only": False,
                            "count": len(repeat_items),
                            "has_more": False,
                            "next_after": None,
                            "items": repeat_items,
                        })
                raise AssertionError(f"unexpected api call: {path}")

            def query(sql, params=()):
                if "info_hash=?" in sql and "torrent_attempts" in sql and "instance_id" in sql:
                    return [("origin", 1, 1, None)] if uhd_attempted[0] else []
                if "info_hash=?" in sql and "grab_history" in sql:
                    return [("film-1", titles["uhd"], "fixture", "snatched")] if uhd_attempted[0] else []
                if "info_hash=?" in sql:
                    return []
                if "COUNT(*) FROM torrent_attempts" in sql:
                    return [(2 + (1 if uhd_attempted[0] else 0),)]
                if "COUNT(*) FROM transfer_bindings" in sql:
                    return [(2,)]
                if "COUNT(*) FROM grab_history" in sql:
                    return [(2 + (1 if uhd_attempted[0] else 0),)]
                raise AssertionError(f"unexpected query: {sql}")

            def q(port, endpoint):
                self.assertEqual(endpoint, "torrents/info")
                if port == 9099:
                    return json.dumps(owner_rows).encode()
                if port == 9098:
                    return json.dumps(mirror_rows).encode()
                raise AssertionError(f"unexpected port: {port}")

            def wait(fn, seconds=120):
                self.assertTrue(fn())

            def wait_for_delivery(count):
                self.assertEqual(count, 4)
                request_state["uhd"] = "available"

            ctx = {
                "api": api,
                "wait": wait,
                "boot": boot,
                "stop": lambda d: None,
                "query": query,
                "q": q,
                "owner": 9099,
                "mirror": 9098,
                "configure": configure,
                "docs": docs,
                "adds": adds,
                "gets": gets,
                "lost": lost,
                "stopped_mirror": lambda: True,
                "policy_revisions": {},
                "scores": {},
                "qualities": {},
                "titles": titles,
                "wait_for_delivery": wait_for_delivery,
                "active": lambda: [("1", "a"), ("2", "b"), ("3", "c"), ("4", "d")],
                "requests": lambda: dict(request_state),
                "config_path": str(cfg_path),
                "wanted_backlog": True,
            }
            run_movie_scheduled_grab(
                ctx,
                "film-1",
                key="uhd",
                expected_deliveries=4,
                expected_active=4,
            )
            return adds, gets, preview_calls, live_calls, owner_rows, mirror_rows

    def test_run_movie_scheduled_grab_wanted_backlog_success_and_repeat_no_duplicate(self):
        for repeat_outcome in ("no_match", "held"):
            adds, gets, preview_calls, live_calls, owner_rows, mirror_rows = self._run_wanted_backlog_case(
                repeat_outcome=repeat_outcome,
            )
            self.assertEqual(adds, ["pack", "hd", "uhd"])
            self.assertEqual(gets, ["pack", "hd", "uhd"])
            self.assertEqual(len(preview_calls), 1)
            self.assertEqual(len(live_calls), 2)
            self.assertEqual(len(owner_rows), 3)
            self.assertEqual(len(mirror_rows), 1)

    def test_run_movie_scheduled_grab_wanted_backlog_rejects_auto_scheduler_race(self):
        with self.assertRaises(AssertionError):
            self._run_wanted_backlog_case(simulate_race=True)
        with self.assertRaises(AssertionError):
            self._run_wanted_backlog_case(live_outcome="held")

    def test_run_movie_scheduled_grab_wanted_backlog_rejects_not_below_cutoff_at_preview(self):
        with self.assertRaises(AssertionError):
            self._run_wanted_backlog_case(below_cutoff=False)

    def test_run_movie_scheduled_grab_wanted_backlog_rejects_repeat_grab_duplicate_fetch_and_bad_revision(self):
        with self.assertRaises(AssertionError):
            self._run_wanted_backlog_case(repeat_outcome="grabbed")
        with self.assertRaises(AssertionError):
            self._run_wanted_backlog_case(
                extra_repeat_items=({"catalog_item_id": "film-1", "node_id": None, "outcome": "no_match"},),
            )
        with self.assertRaises(AssertionError):
            self._run_wanted_backlog_case(extra_repeat_fetch=True)
        with self.assertRaises(AssertionError):
            self._run_wanted_backlog_case(selection_revision="D" * 64)

    def test_wanted_search_diagnostics_sanitizes_and_counts_outcomes_and_duplicates(self):
        diag = _wanted_search_diagnostics(
            "wanted_repeat",
            "uhd",
            {
                "count": 4,
                "has_more": False,
                "next_after": None,
                "selection_revision": "e" * 64,
                "items": [
                    {"catalog_item_id": "secret-film-id", "node_id": None, "outcome": "no_match", "title": "Secret Title"},
                    {"catalog_item_id": "secret-film-id", "node_id": None, "outcome": "held"},
                    {"catalog_item_id": "other-film-id", "node_id": "ep-99", "outcome": "bogus_secret"},
                    "non-dict-row",
                ],
            },
        )
        self.assertEqual(
            diag["outcomes"],
            {"preview": 0, "grabbed": 0, "no_match": 1, "held": 1},
        )
        self.assertEqual(diag["unexpected_outcomes"], 1)
        self.assertEqual(diag["duplicate_targets"], 1)
        self.assertEqual(diag["non_dict_items"], 1)
        self.assertTrue(diag["has_selection_revision"])
        self.assertTrue(diag["valid_selection_revision"])
        serialized = json.dumps(diag, sort_keys=True)
        self.assertNotIn("secret-film-id", serialized)
        self.assertNotIn("Secret Title", serialized)
        self.assertNotIn("bogus_secret", serialized)
        self.assertNotIn("ep-99", serialized)


if __name__ == "__main__":
    unittest.main()
