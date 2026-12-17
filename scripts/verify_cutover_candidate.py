#!/usr/bin/env python3
"""Check one movie against a pinned reconciliation ledger and a restored backup.

Use an offline container with /detached (Monarr manual database backups),
/ledger (completed primary proof), /candidate (trial-review.json), /live
(Library) all mounted read-only. Only /tmp should be writable and disposable.
Print counts only. A successful check is evidence for rehearsal, never authority
to apply a transition or change ownership.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import stat
import tempfile
import time

from reconcile_legacy_library import opened, stamp


class Hold(Exception):
    """An operator-safe reason to keep the current owner."""


def require(ok, reason):
    if not ok:
        raise Hold(reason)


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def readonly(path):
    require(stat.S_ISREG(path.lstat().st_mode) and not any(
        os.path.lexists(str(path) + suffix) for suffix in ("-wal", "-shm", "-journal")
    ), "database is not a standalone file")
    db = sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)
    db.execute("pragma trusted_schema=off")
    db.execute("pragma temp_store=memory")
    db.execute("pragma query_only=on")
    return db


def restore(backup_digest, target):
    # Never infer the desired return point from directory order or timestamps.
    matches = []
    for meta in Path("/detached").glob("radarr-*.json"):
        ms = meta.lstat()
        require(stat.S_ISREG(ms.st_mode) and ms.st_size <= 65536 and ms.st_nlink == 1
                and stat.S_IMODE(ms.st_mode) == 0o600, "unsafe backup metadata")
        rec = json.loads(meta.read_bytes())
        if rec["sha256"] == backup_digest:
            matches.append((meta, rec))
    require(len(matches) == 1, "expected exactly one pinned backup")
    meta, rec = matches[0]
    require(rec["domain"] == "radarr" and meta.stem == "radarr-" + str(rec["id"]),
            "wrong backup identity")
    src = meta.with_suffix(".sqlite3")
    before = src.lstat()
    require(before.st_uid == meta.stat().st_uid and before.st_nlink == 1
            and stat.S_ISREG(before.st_mode) and stat.S_IMODE(before.st_mode) == 0o600
            and (before.st_dev, before.st_ino, before.st_size, list(divmod(before.st_ctime_ns, 10**9)))
            == (rec["dev"], rec["ino"], rec["size"], rec["change"]),
            "backup identity changed")
    require(not any(os.path.lexists(str(src) + s) for s in ("-wal", "-shm", "-journal")),
            "unexpected backup side files")
    shutil.copyfile(src, target)
    require(stamp(src.lstat()) == stamp(before) and digest(target) == backup_digest,
            "restored digest mismatch")
    db = readonly(target)
    require(db.execute("pragma integrity_check").fetchall() == [("ok",)]
            and not db.execute("pragma foreign_key_check").fetchone(), "restored database integrity")
    require(db.execute("select max(version) from schema_migrations").fetchone() == (71,),
            "review changed schema before use")
    return db, rec["time"]


def verify_owner(db, c, category):
    owner, mid, root, path = (c[k] for k in ("owner", "media_file_id", "root", "path"))
    def absent(sql, *args):
        return db.execute(sql, args).fetchone() is None

    require(root.startswith("/data/Library/movies/") and Path(path).parent == Path(root)
            and str(Path(path)) == path and ".." not in Path(path).parts,
            "movie outside a dedicated root")
    require(db.execute("select kind,root_path from catalog_items where id=?", (owner,)).fetchall()
            == [("movie", root)], "catalog owner changed")
    for (other,) in db.execute("select root_path from catalog_items where id<>? and root_path<>''", (owner,)):
        require(not (Path(other).is_relative_to(root) or Path(root).is_relative_to(other)),
                "overlapping catalog root")
    ids = db.execute("select value from external_ids where catalog_item_id=? and lower(scheme)='tmdb'",
                     (owner,)).fetchall()
    require(len(ids) == 1 and ids[0][0] and absent(
        "select 1 from external_ids where lower(scheme)='tmdb' and value=? and catalog_item_id<>?",
        ids[0][0], owner), "ambiguous external identity")
    files = db.execute("""select id,path,dev,ino,size_bytes,superseded,source_info_hash
        from media_files where catalog_item_id=? or (dev=? and ino=?) or path=?
        or substr(path,1,length(?)+1)=?||'/'""",
        (owner, c["dev"], c["ino"], path, root, root)).fetchall()
    require(len(files) == 1 and files[0][:6] == (mid, path, c["dev"], c["ino"], c["size"], 0)
            and not files[0][6], "shared file, transfer source or replaced revision")
    require(db.execute("select file_path,match_confidence from plex_items where catalog_item_id=?",
                       (owner,)).fetchall() == [(path, "exact_guid")], "Plex mapping needs review")
    for table in ("transfer_bindings", "transfer_bindings_v41", "retention_queue",
                  "request_provision_jobs", "request_provision_receipts", "media_issues",
                  "request_availability_effects", "video_repair_intents", "torrent_repair_intents",
                  "grab_history", "import_effects", "subtitle_history"):
        require(absent(f"select 1 from {table} where catalog_item_id=?", owner),
                "review obligations in " + table)
    require(absent("select 1 from media_requests where catalog_item_id=? or cast(tmdb_id as text)=?",
                   owner, str(ids[0][0])), "review requests")
    require(absent("select 1 from import_notification_claims where media_file_id=?", mid),
            "delivery claim exists")
    for suffix in ("", "_v41"):
        require(absent(f"""select 1 from transfer_file_bindings{suffix}
                        where catalog_item_id=? or media_file_id=? or (dev=? and ino=?)""",
                       owner, mid, c["dev"], c["ino"]), "transfer selection overlaps movie")
        require(absent(f"""select 1 from torrent_attempts{suffix} a, json_tree(a.target_json) j
                           where j.atom in (?,?) or a.category=? collate nocase""",
                       owner, mid, category), "transfer attempt needs review")
        require(absent(f"select 1 from transfers{suffix} where category=? collate nocase", category),
                "category occupied in backup")
    jobs = db.execute("""select catalog_item_id,media_file_id,job_kind,status,dry_run
        from postprocess_jobs where catalog_item_id=? or media_file_id=?""", (owner, mid)).fetchall()
    require(len(jobs) == 3 and set(jobs) == {
        (owner, mid, "subtitle_fetch", "planned", 1),
        (owner, mid, "integrity_check", "healthy", 1),
        (owner, mid, "transcode", "planned_in_place_dry_run", 1),
    }, "post-processing work changed")
    return len(jobs)


def verify_bytes(db, c):
    ledger = readonly(Path("/ledger/results.db"))
    require(ledger.execute("select catalog,guid from source").fetchall() == [(c["catalog"], c["guid"])],
            "wrong proof ledger")
    proof = ledger.execute("""select p.owner,p.path,p.root,p.dev,p.ino,p.size,c.sha256,c.live_stamp
        from plan p join checks c on c.seq=p.seq and c.id=p.id
        where c.result='matched' and p.size=c.size and c.reference_stamp is not null and p.id=?""",
        (c["media_file_id"],)).fetchall()
    ledger.close()
    require(len(proof) == 1 and proof[0][:6] == tuple(c[k] for k in ("owner","path","root","dev","ino","size"))
            and proof[0][6].hex() == c["sha256"] and json.loads(proof[0][7]) == c["live_stamp"],
            "candidate differs from verified ledger")
    relative = c["path"].removeprefix("/data/Library/")
    with opened("/live", relative) as (fd, before):
        require(list(before) == c["live_stamp"] and os.fstat(fd).st_nlink == 1, "changed live identity")
        with os.fdopen(os.dup(fd), "rb") as f:
            require(hashlib.file_digest(f, "sha256").digest() == proof[0][6], "changed live bytes")
        with opened("/live", relative) as (again, after):
            require(before == stamp(os.fstat(fd)) == after and os.fstat(again).st_nlink == 1,
                    "file changed during check")
    revisions = db.execute("select sha256,stat_token from media_file_revisions where media_file_id=?",
                           (c["media_file_id"],)).fetchall()
    token = ":".join(map(str, (*before[:3], *divmod(before[3],10**9), *divmod(before[4],10**9))))
    require(not revisions or revisions == [(proof[0][6], token)], "conflicting catalog revision")
    return bool(revisions)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backup-sha256", required=True)
    parser.add_argument("--category", required=True)
    args = parser.parse_args()
    os.umask(0o077)
    require(args.category.strip() == args.category and bool(args.category), "invalid category")
    for folder in ("/candidate", "/ledger", "/live", "/detached"):
        require(os.statvfs(folder).f_flag & os.ST_RDONLY, "inputs must be read-only")
    candidate = Path("/candidate/trial-review.json")
    require(stat.S_ISREG(candidate.lstat().st_mode), "unsafe candidate file")
    c = json.loads(candidate.read_bytes())
    require(c["status"] == "review only" and c["requires_live_review"] is True, "wrong trial record")
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        start = time.monotonic()
        db, when = restore(args.backup_sha256, Path(tmp) / "restored.db")
        elapsed = round(time.monotonic() - start, 2)
        jobs = verify_owner(db, c, args.category)
        recorded = verify_bytes(db, c)
        holds = dict(db.execute("select source,count(*) from transfer_resolution_holds group by source"))
        blocked = db.execute("""select count(*) from postprocess_jobs
            where job_kind='subtitle_fetch' and status='blocked'""").fetchone()[0]
        db.close()
        print(json.dumps(dict(backup_utc=when, restore_and_integrity_seconds=elapsed,
              verified_bytes=c["size"], isolated_dry_run_jobs=jobs, catalog_revision_present=recorded,
              transfer_holds=holds, blocked_subtitle_jobs=blocked, live_authority=False)))


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        # Suppress database values, media names, filesystem paths and credential material.
        message = str(exc) if isinstance(exc, Hold) else type(exc).__name__
        raise SystemExit("HOLD " + message) from None
