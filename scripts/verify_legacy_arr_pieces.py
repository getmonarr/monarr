#!/usr/bin/env python3
"""Check original Sonarr/Radarr import receipts and all intersecting torrent pieces.

Requires read-only /input, /ownership, /current, /data, and the historical
database files /oldsonarr/sonarr.db, /oldsonarr/sonarr.db-wal, /radarr/radarr.db.
Use private /arrstate and disposable /tmp mounts. Pin the manifest SHA-256
and source GUID independently. No network, media or production DB writes.
"""
import argparse
from contextlib import closing
import fcntl
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import time

from verify_legacy_pieces import Hold, data_path, manifest, opened, require, stamp, verify


CATALOG = Path("/input/monarr.db")
INVENTORY = Path("/ownership/piece-evidence.json")
IMPORTS = Path("/ownership/arr/arr-candidates.json")
LEDGER = Path("/arrstate/arr.db")


def source_file(path, expected, destination=None):
    """Copy the historical WAL pair only after checking each input stream."""
    digest = hashlib.sha256()
    with opened("/", str(path).lstrip("/")) as (fd, initial):
        while block := os.read(fd, 2**20):
            digest.update(block)
            if destination:
                destination.write(block)
        require(initial == stamp(os.fstat(fd)) == stamp(path.lstat()), "source_changed")
    require(digest.hexdigest() == expected, "source_digest")


def connect(path, scratch=False):
    mode = "?mode=rw" if scratch else "?mode=ro&immutable=1"
    db = sqlite3.connect(path.as_uri() + mode, uri=True)
    db.row_factory = sqlite3.Row
    db.execute("PRAGMA query_only=ON")
    db.execute("PRAGMA temp_store=MEMORY")
    db.execute("PRAGMA trusted_schema=OFF")
    require(db.execute("PRAGMA quick_check(1)").fetchone()[0] == "ok", "source_integrity")
    return db


def catalog_row(db, candidate, item):
    row = db.execute("""
        SELECT f.id,f.path,f.size_bytes,f.dev,f.ino,c.root_path
        FROM media_files f JOIN catalog_items c ON f.catalog_item_id=c.id
        WHERE f.id=? AND f.catalog_item_id=? AND c.kind=? AND f.superseded=0
          AND f.source_info_hash IS NULL
          AND NOT EXISTS(SELECT 1 FROM media_file_revisions WHERE media_file_id=f.id)
          AND EXISTS(SELECT 1 FROM external_ids x WHERE x.catalog_item_id=c.id
                   AND lower(x.scheme)=? AND x.value=?)""",
        (candidate["media_file_id"], candidate["catalog_item_id"],
         "tv" if candidate["application"] == "sonarr" else "movie",
         candidate["external_scheme"], str(candidate["external_id"]))).fetchone()
    require(row and row[5] and row[1].startswith(row[5].rstrip("/") + "/"), "catalog_owner")
    require(tuple(row[:5]) == tuple(candidate[k] for k in (
        "media_file_id", "recorded_path", "size_bytes", "dev", "ino"))
        == tuple(item[k] for k in ("id", "path", "size_bytes", "dev", "ino")),
        "catalog_identity")
    require(item["source_info_hash"] is None and len(item["current"]) == 1,
            "ambiguous_inventory")
    cur = item["current"][0]
    require((cur["path"], cur["index"], cur["hash"], cur["info_sha256"]) ==
            (candidate["payload_path"], candidate["file_index"], candidate["original_download_id"],
             candidate["metainfo_sha256"]), "inventory_binding")
    return tuple(row) + (candidate["original_download_id"],)


def check_history(db, c):
    """Tie a retired server's import to one exact active file and external owner."""
    tv = c["application"] == "sonarr"
    require((c["application"], c["external_scheme"]) in (("sonarr", "tvdb"), ("radarr", "tmdb")),
            "application")
    if tv:
        row = db.execute("""
            SELECT s.Id, s.TvdbId, s.Path, f.RelativePath, f.Size
            FROM EpisodeFiles f JOIN Series s ON s.Id=f.SeriesId
            JOIN Episodes e ON e.SeriesId=s.Id AND e.EpisodeFileId=f.Id
            WHERE f.Id=? AND e.Id=?""", (c["source_file_id"], c["source_episode_id"])).fetchone()
    else:
        require(c["source_episode_id"] is None, "movie_episode")
        row = db.execute("""
            SELECT m.Id, meta.TmdbId, m.Path, f.RelativePath, f.Size
            FROM MovieFiles f JOIN Movies m ON m.Id=f.MovieId AND m.MovieFileId=f.Id
            JOIN MovieMetadata meta ON meta.Id=m.MovieMetadataId WHERE f.Id=?""",
            (c["source_file_id"],)).fetchone()
    require(row and row[0] == c["source_id"] and row[1] == c["external_id"]
            and row[2].rstrip("/") + "/" + row[3] == c["recorded_path"]
            and row[4] == c["size_bytes"], "historical_file")
    owner = "SeriesId" if tv else "MovieId"

    def event(key, kind):
        r = db.execute("SELECT * FROM History WHERE Id=?", (key,)).fetchone()
        require(r and r["EventType"] == kind and r[owner] == c["source_id"]
                and (not tv or r["EpisodeId"] == c["source_episode_id"])
                and r["DownloadId"].lower() == c["original_download_id"], "download_id")
        return r["Date"], json.loads(r["Data"])

    date, imp = event(c["source_history_id"], 3)
    require(date == c["source_imported_at"] and imp["downloadClient"].lower() == "qbittorrent"
            and int(imp["fileId"]) == c["source_file_id"] and imp["importedPath"] == c["recorded_path"]
            and imp["droppedPath"] == c["payload_path"], "import_receipt")
    for key in c["grab_history_ids"]:
        when, grab = event(key, 1)
        require(when <= date and grab["torrentInfoHash"].lower() == c["original_download_id"],
                "grab_receipt")


def authority(db, c):
    if c["grab_history_ids"]:
        return "arr_grab_import"
    # An import-only match also needs a saved original hash on another
    # active link owned by the same catalog item and on the indexed payload.
    same = (c["dev"], c["ino"], c["size_bytes"], c["original_download_id"])
    sibling = db.execute("""
        SELECT 1 FROM media_files WHERE dev=? AND ino=? AND size_bytes=?
          AND lower(source_info_hash)=? AND catalog_item_id=? AND id<>? AND path<>?
          AND superseded=0""", (*same, c["catalog_item_id"], c["media_file_id"],
                                 c["recorded_path"])).fetchone()
    alias = db.execute("""
        SELECT 1 FROM inode_index WHERE dev=? AND ino=? AND size_bytes=?
          AND lower(source_transfer_hash)=? AND path=?""", (*same, c["payload_path"])).fetchone()
    require(sibling and alias, "no_second_receipt")
    return "arr_import_alias"


def prepare(args):
    for root in ("/data", "/current", "/ownership", "/input", "/oldsonarr", "/radarr"):
        require(os.statvfs(root).f_flag & os.ST_RDONLY and not Path(root).is_symlink(), "mount")
    for path in (CATALOG, Path("/radarr/radarr.db")):
        for suffix in ("-wal", "-journal", "-shm", ".cli.sock"):
            require(not os.path.lexists(str(path) + suffix), "detached_required")
    require(all(p.resolve(strict=True) == p for p in (IMPORTS, INVENTORY)), "symlink_input")
    raw = IMPORTS.read_bytes()
    require(hashlib.sha256(raw).hexdigest() == args.manifest_sha256, "manifest_digest")
    doc = json.loads(raw)
    expected = doc["hashes"]
    binding = (expected["/copy/monarr.db"], expected["/review/piece-evidence.json"],
               args.source_guid, args.manifest_sha256)
    source_file(CATALOG, binding[0])
    raw = INVENTORY.read_bytes()
    require(hashlib.sha256(raw).hexdigest() == binding[1], "inventory_digest")
    items = json.loads(raw)["items"]
    by_id = {item["id"]: item for item in items}
    candidates = doc["candidates"]
    require(len(by_id) == len(items) and candidates
            and len({x["media_file_id"] for x in candidates}) == len(candidates)
            and len({(x["original_download_id"], x["file_index"]) for x in candidates})
            == len(candidates), "duplicate_input")
    require({c["media_file_id"] for c in candidates} == {
        item["id"] for item in items if not (item["flags"]["same_snapshot_file"]
                                            or item["flags"]["user_has_hash"])
    }, "candidate_scope")
    plans = []
    with tempfile.TemporaryDirectory(dir="/tmp") as work:
        # Replay WAL only on the temporary copy. The historical source is
        # mounted read-only and the main application never opens its files.
        for name in ("sonarr.db", "sonarr.db-wal"):
            path = Path("/oldsonarr") / name
            with (Path(work) / name).open("xb") as out:
                source_file(path, expected[str(path)], out)
        movie = Path("/radarr/radarr.db")
        source_file(movie, expected[str(movie)])
        with (closing(connect(Path(work) / "sonarr.db", True)) as tv,
              closing(connect(movie)) as film, closing(connect(CATALOG)) as db):
            require(not db.execute("SELECT 1 FROM catalog_items WHERE kind IS NULL OR kind NOT IN ('movie','tv') LIMIT 1").fetchone(), "catalog_scope")
            for c in candidates:
                item = by_id[c["media_file_id"]]
                row = catalog_row(db, c, item)
                check_history(tv if c["application"] == "sonarr" else film, c)
                plans.append((row, item, authority(db, c)))
    return binding, plans


def run(out, binding, plans, limit):
    out.executescript("""
        CREATE TABLE IF NOT EXISTS source(catalog TEXT, inventory TEXT, guid TEXT, arr_manifest TEXT);
        CREATE TABLE IF NOT EXISTS verified(
            media_file_id TEXT PRIMARY KEY, sha256 BLOB NOT NULL CHECK(length(sha256)=32),
            dev INTEGER, ino INTEGER, size_bytes INTEGER, mtime_ns INTEGER, ctime_ns INTEGER,
            stat_token TEXT, snapshot_token TEXT, source TEXT, verified_at INTEGER,
            info_hash TEXT, file_index INTEGER, payload_path TEXT, metainfo_sha256 TEXT);
        CREATE TABLE IF NOT EXISTS holds(media_file_id TEXT PRIMARY KEY, reason TEXT);
    """)
    with out:
        if not out.execute("SELECT 1 FROM source").fetchone():
            out.execute("INSERT INTO source VALUES (?,?,?,?)", binding)
        require(out.execute("SELECT * FROM source").fetchall() == [binding], "input_changed")
    done = {k: (a, b) for k, a, b in out.execute(
        "SELECT media_file_id,stat_token,snapshot_token FROM verified")}
    require(done.keys() <= {row[0] for row, _, _ in plans}, "stale_ledger")
    attempted = new = 0
    for row, item, source in sorted(plans, key=lambda v: (v[0][0] not in done, v[0][2], v[0][0])):
        key = row[0]
        if key not in done:
            if limit is not None and attempted >= limit:
                break
            attempted += 1
        try:
            proof = verify(item, row, done.get(key))
            if proof is None:
                continue
        except (Hold, OSError, ValueError, TypeError, KeyError, IndexError, OverflowError, AttributeError) as exc:
            reason = str(exc) if isinstance(exc, Hold) else "invalid_or_unavailable"
            with out:
                out.execute("DELETE FROM verified WHERE media_file_id=?", (key,))
                out.execute("INSERT OR REPLACE INTO holds VALUES (?,?)", (key, reason))
            continue
        with out:
            out.execute("INSERT OR REPLACE INTO verified VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                        (*proof[:9], source, *proof[10:]))
            out.execute("DELETE FROM holds WHERE media_file_id=?", (key,))
        new += 1
        if new % 25 == 0:
            print(json.dumps(dict(new=new, updated=int(time.time()))), flush=True)
    print(json.dumps(dict(new=new, verified=out.execute("SELECT count(*) FROM verified").fetchone()[0],
                          holds=dict(out.execute("SELECT reason,count(*) FROM holds GROUP BY reason")))))


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-guid", required=True)
    parser.add_argument("--manifest-sha256", required=True)
    parser.add_argument("--limit", type=int)
    parser.add_argument("--plan-only", action="store_true", help="validate all records without reading media")
    args = parser.parse_args()
    require(args.source_guid.isdigit() and (args.limit is None or args.limit > 0), "arguments")
    binding, plans = prepare(args)
    if args.plan_only:
        for row, item, _ in plans:
            cur = item["current"][0]
            files, _, _, _ = manifest("/current", cur, row[-1])
            require(0 <= cur["index"] < len(files) and files[cur["index"]][1:] ==
                    (row[2], data_path(cur["path"])), "slot_identity")
        print(json.dumps(dict(planned=len(plans), alias=sum(src == "arr_import_alias" for _, _, src in plans))))
        return
    require(LEDGER.parent.resolve() == LEDGER.parent and not LEDGER.is_symlink()
            and not LEDGER.parent.stat().st_mode & 0o077, "private_state")
    lock = os.open("/arrstate/run.lock", os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock, "w"), closing(sqlite3.connect(LEDGER)) as out:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run(out, binding, plans, args.limit)


if __name__ == "__main__":
    try:
        main()
    except Hold as exc:
        sys.exit("Verification stopped: " + str(exc))
    except (OSError, ValueError, KeyError, TypeError, sqlite3.Error, IndexError, OverflowError, AttributeError):
        sys.exit("Verification stopped. Check pinned sources and private storage.")
