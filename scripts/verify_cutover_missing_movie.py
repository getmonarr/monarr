#!/usr/bin/env python3
"""Offline preflight for one missing movie. Never grants permission to acquire.

Mount the pinned manual database backups at /detached, a private review at
/candidate/trial-review.json and the real media tree at /data, all read-only.
Only /tmp should be writable. Independently check live Plex, download clients,
the current wanted list, writer exclusion and normal release approval.
"""
import argparse
import datetime as dt
import json
import os
from pathlib import Path
import re
import stat
import tempfile
import unicodedata
from contextlib import closing

from verify_cutover_candidate import Hold, digest, require, restore

MOVIES = Path("/data/Library/movies")
DUTIES = (
    "media_files", "catalog_nodes", "postprocess_jobs", "retention_queue", "grab_history",
    "request_provision_jobs", "request_provision_receipts", "request_availability_effects",
    "media_issues", "media_requests", "import_effects", "watch_events", "plex_items",
    "plex_watch_ingested", "subtitle_tracks", "subtitle_history", "subtitle_blacklist",
    "torrent_repair_intents", "video_repair_intents", "release_blocklist", "blocklist_entries",
    "transfer_bindings", "transfer_bindings_v41", "transfer_file_bindings",
    "transfer_file_bindings_v41", "livetv_vod_mappings", "youtube_channels", "rss_feeds",
)


def normalized(text):
    return "".join(c for c in unicodedata.normalize("NFKD", text.casefold()) if c.isalnum())


def overlaps(a, b):
    left, right = (unicodedata.normalize("NFC", os.path.normpath(p)).casefold().rstrip("/") + "/"
                   for p in (a, b))
    return left.startswith(right) or right.startswith(left)


def timestamp(value):
    when = dt.datetime.fromisoformat(value)
    require(when.tzinfo is not None, "unqualified release date")
    return when.astimezone(dt.timezone.utc)


def describe(db, owner):
    """Use explicit home releases, a conservative subset of Radarr availability."""
    rows = db.execute("""SELECT title,year,external_id,quality_profile,root_path,metadata_json
        FROM catalog_items WHERE id=? AND kind='movie' AND monitored=1 AND status='wanted'""",
                      (owner,)).fetchall()
    require(len(rows) == 1, "expected one monitored wanted movie")
    title, year, external, quality, root, raw = rows[0]
    meta = json.loads(raw)
    require(meta["source_app"].lower() == "radarr" and meta["has_file"] is False
            and meta["size_on_disk"] == 0 and meta["root_folder_path"] == str(MOVIES),
            "not a missing production movie")
    require(meta["status"] == "released" and meta["minimum_availability"] == "released"
            and meta.get("minimumAvailability", "released") == "released",
            "review release policy")
    releases = [timestamp(meta[k]) for k in ("digital_release", "physical_release") if meta.get(k)]
    delay = meta.get("availability_delay_days", 0)
    require(releases and type(delay) is int and 0 <= delay <= 365 and
            min(releases) + dt.timedelta(days=delay) <= dt.datetime.now(dt.timezone.utc),
            "home release or delay pending")
    require(type(year) is int and title.strip() and Path(root).parent == MOVIES
            and normalized(Path(root).name) == normalized(title) + str(year),
            "movie root needs review")
    require(quality and db.execute("""SELECT count(*) FROM quality_profiles
            WHERE kind='movie' AND (id=? OR name=?)""", (quality, quality)).fetchone() == (1,),
            "no unique movie quality profile")
    ids = {}
    for scheme, pattern in (("tmdb", "[1-9][0-9]*"), ("imdb", "tt[0-9]+")):
        values = db.execute("SELECT value FROM external_ids WHERE catalog_item_id=? AND lower(scheme)=?",
                            (owner, scheme)).fetchall()
        require(len(values) == 1 and re.fullmatch(pattern, values[0][0])
                and values[0][0] == str(meta[scheme + "_id"])
                and db.execute("""SELECT count(*) FROM external_ids WHERE lower(scheme)=?
                    AND lower(trim(value))=?""", (scheme, values[0][0])).fetchone() == (1,),
                "missing or conflicting movie identity")
        ids[scheme + "_id"] = values[0][0]
    require(external == ids["imdb_id"], "conflicting catalog identity")
    return dict(status="review only", requires_live_review=True, selection="missing",
                owner=owner, root=root, title=title, year=year, quality_profile=quality,
                release_date=min(releases).isoformat().replace("+00:00", "Z"), **ids)


def title_keys(db, c):
    raw, = db.execute("SELECT metadata_json FROM catalog_items WHERE id=?", (c["owner"],)).fetchone()
    meta = json.loads(raw)
    return {normalized(t) for t in [c["title"], meta.get("original_title"),
                                     *meta.get("alternative_titles", [])] if t and normalized(t)}


def verify_owner(db, c, category, save_path, *, allow_enrolled=False):
    save_path = str(save_path)
    owner, root = c["owner"], c["root"]
    require(c == describe(db, owner), "review no longer matches catalog")
    require(re.fullmatch("[A-Za-z0-9][A-Za-z0-9_.-]*", category), "invalid category")
    for p in (root, save_path):
        require(p.startswith("/data/") and ".." not in Path(p).parts and str(Path(p)) == p
                and "\\" not in p and p.isprintable(), "noncanonical route")
    require(not overlaps(root, save_path) and not overlaps("/data/Library", save_path),
            "movie and download routes overlap")
    for table in DUTIES:
        require(not db.execute(f"SELECT 1 FROM {table} WHERE catalog_item_id=?", (owner,)).fetchone(),
                "prior obligation in " + table)
    require(not db.execute("SELECT 1 FROM kv_settings WHERE key='movie_owner:claim:v1'").fetchone(),
            "prior acquisition claim")
    scope = db.execute("SELECT value_json FROM kv_settings WHERE key='movie_owner:scope:v1'").fetchall()
    if allow_enrolled:
        require(len(scope) == 1, "missing enrolled scope")
        stored = json.loads(scope[0][0])
        require(stored.pop("instance_id") and re.fullmatch("[0-9a-f]{32}", stored.pop("generation"))
                and stored == dict(selection="missing", item_id=owner, root=root,
                                   category=category, save_path=save_path), "scope mismatch")
    else:
        require(not scope, "prior acquisition scope")
    keys = title_keys(db, c)
    tmdb, imdb = c["tmdb_id"], c["imdb_id"]
    for other, title, kind, path, external, raw in db.execute(
            "SELECT id,title,kind,root_path,external_id,metadata_json FROM catalog_items WHERE id<>?",
            (owner,)):
        if path:
            require(not any(overlaps(path, p) for p in (root, save_path))
                    and normalized(path) != normalized(root), "overlapping catalog root")
        if kind == "movie":
            meta = json.loads(raw)
            require(external not in (tmdb, imdb, "tmdb:" + tmdb, "imdb:" + imdb)
                    and str(meta.get("tmdb_id")) != tmdb and meta.get("imdb_id") != imdb
                    and normalized(title) not in keys, "another catalog identity matches")
    for table, cols in (("media_requests", "external_id,tmdb_id,root_path"),
                        ("media_issues", "NULL,tmdb_id,NULL"),
                        ("import_exclusions", "external_id,NULL,NULL")):
        for title, ext, number, path in db.execute(f"SELECT title,{cols} FROM {table}"):
            require(normalized(title or "") not in keys and str(number) != tmdb
                    and ext not in (tmdb, imdb, "tmdb:" + tmdb, "imdb:" + imdb)
                    and path != root, "conflicting " + table)
    for title, guids in db.execute("SELECT title,guid_json FROM plex_items"):
        require(normalized(title or "") not in keys and not re.search(
            rf"(?:tmdb|themoviedb)://{tmdb}(?![0-9])|{imdb}(?![0-9])", guids or "", re.I),
            "Plex inventory matches movie")
    for table in ("torrent_attempts", "torrent_attempts_v41", "transfers", "transfers_v41",
                  "usenet_jobs", "external_usenet_submissions", "transfer_recovery"):
        # This first transition starts from empty submission ledgers. Later
        # acquisitions need a separate reconciliation of outstanding attempts.
        require(not db.execute(f"SELECT 1 FROM {table}").fetchone(), "review " + table)
    for table, field in (("media_files", "path"), ("inode_index", "path"),
                         ("plex_items", "file_path"), ("subtitle_tracks", "path")):
        for path, in db.execute(f"SELECT {field} FROM {table} WHERE {field} IS NOT NULL"):
            if path:
                require(not any(overlaps(path, p) for p in (root, save_path)),
                        "indexed file overlaps route")
    return keys


def empty_directory(path):
    p = Path(path)
    require(p.resolve(strict=True) == p and p.is_dir() and not any(p.iterdir()),
            "expected canonical empty directory")
    return p.stat()


def verify_locations(c, save_path):
    movie, incoming = empty_directory(c["root"]), empty_directory(save_path)
    require(movie.st_dev == incoming.st_dev and movie.st_ino != incoming.st_ino,
            "unsafe cross-device or aliased destinations")
    require(sum(normalized(p.name) == normalized(Path(c["root"]).name)
                for p in MOVIES.iterdir()) == 1, "conflicting movie directory")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("backup-sha256", "review-sha256", "category", "save-path"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--allow-enrolled", action="store_true",
                        help="Require the matching post-start scope. Check generation and instance separately.")
    args = parser.parse_args()
    os.umask(0o077)
    for folder in ("/candidate", "/detached", "/data"):
        require(os.statvfs(folder).f_flag & os.ST_RDONLY, "inputs must be read-only")
    review = Path("/candidate/trial-review.json")
    require(stat.S_ISREG(review.lstat().st_mode) and review.stat().st_size <= 65536
            and digest(review) == args.review_sha256, "review digest mismatch")
    c = json.loads(review.read_bytes())
    verify_locations(c, args.save_path)
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        db, when = restore(args.backup_sha256, Path(tmp) / "restored.db")
        with closing(db):
            verify_owner(db, c, args.category, args.save_path, allow_enrolled=args.allow_enrolled)
            holds = dict(db.execute("SELECT source,count(*) FROM transfer_resolution_holds GROUP BY source"))
    verify_locations(c, args.save_path)
    require(digest(review) == args.review_sha256, "review changed")
    print(json.dumps(dict(backup_utc=when, isolated_empty_movie=True, prior_acquisition=False,
                          transfer_holds=holds, live_authority=False), sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        raise SystemExit("HOLD " + (str(exc) if isinstance(exc, Hold) else type(exc).__name__)) from None
