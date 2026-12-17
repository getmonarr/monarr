#!/usr/bin/env python3
"""Audit one staged legacy movie revision against its exact stopped database.

Mount detached directories /before, /after and /candidate read-only in an
offline container. Both database files must be named monarr.db. Never use a
daemon directory or a manual backup taken while a backup job was running.
This checks the database delta only. It cannot grant a writer lease.
"""
import argparse
import json
import os
from contextlib import closing
from pathlib import Path

from verify_cutover_candidate import Hold, digest, readonly, require, verify_owner


def pin(path, expected):
    require(path.resolve(strict=True) == path and path.is_file()
            and path.stat().st_nlink == 1 and os.statvfs(path).f_flag & os.ST_RDONLY,
            "expected a private read-only input")
    require(digest(path) == expected, "input digest mismatch")


def quote(name):
    return '"' + name.replace('"', '""') + '"'


def unchanged(before, after, name, definition, mid):
    table = quote(name)
    order = "rowid"
    if "WITHOUT ROWID" in definition.upper():
        keys = sorted((col[5], col[1]) for col in before.execute(f"pragma table_info({table})")
                      if col[5])
        require(keys, "missing ordering key")
        order = ",".join(quote(col) for _, col in keys)
    where, params = "", ()
    if name in ("media_file_revisions", "media_file_details"):
        where, params = "where media_file_id is not ?", (mid,)
    sql = f"select {order}, * from {table} {where} order by {order}"
    left, right = before.execute(sql, params), after.execute(sql, params)
    while True:
        rows = left.fetchmany(128)
        require(rows == right.fetchmany(128), "unexpected row difference")
        if not rows:
            return


def compare(before, after, movie, category):
    mid = movie["media_file_id"]
    for db in (before, after):
        require(db.execute("select max(version) from schema_migrations").fetchone() == (71,),
                "review schema changes first")
        require(db.execute("pragma integrity_check").fetchall() == [("ok",)]
                and not db.execute("pragma foreign_key_check").fetchone(), "invalid database")
        require(not db.execute("""select 1 from arr_commands
            where lower(trim(status))='started' and ended_at is null
            and ((lower(trim(domain)) in ('sonarr','radarr') and lower(trim(name))='backup')
              or (lower(trim(domain))='lidarr' and lower(trim(name))='rescanfolders'))""").fetchone(),
                "unfinished startup repair")
        verify_owner(db, movie, category)
    for query in ("pragma user_version", "pragma application_id",
                  "select rowid,* from sqlite_schema order by rowid"):
        require(before.execute(query).fetchall() == after.execute(query).fetchall(),
                "schema changed")
    tables = before.execute("select name,sql from sqlite_schema where type='table'").fetchall()
    for name, definition in tables:
        unchanged(before, after, name, definition, mid)

    proof = "select * from media_file_revisions where media_file_id=?"
    require(not before.execute(proof, (mid,)).fetchone(), "previously verified movie")
    dev, ino, size, ctime, mtime = movie["live_stamp"]
    token = ":".join(map(str, (dev, ino, size, *divmod(ctime, 10**9), *divmod(mtime, 10**9))))
    sha = bytes.fromhex(movie["sha256"])
    require(len(sha) == 32 and (dev, ino, size) == (movie["dev"], movie["ino"], movie["size"])
            and after.execute(proof, (mid,)).fetchall() == [(mid, sha, token)],
            "revision does not match the reviewed movie")

    query = "select rowid,* from media_file_details where media_file_id=?"
    old = before.execute(query, (mid,))
    cache = {"mediainfo_json", "mediainfo_probed_at", "mediainfo_fingerprint"}
    fields = [col[0] for col in old.description]
    require(cache.issubset(fields), "unexpected cache schema")
    rows = old.fetchall()
    expected = [tuple(None if k in cache else v for k, v in zip(fields, row)) for row in rows]
    require(len(rows) <= 1 and expected == after.execute(query, (mid,)).fetchall(),
            "unexpected metadata change")
    return dict(tables=len(tables), revisions_added=1, changed_details=int(expected != rows),
                live_authority=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before-sha256", "after-sha256", "review-sha256", "category"):
        parser.add_argument("--" + name, required=True)
    args = parser.parse_args()
    require(args.category and args.category.strip() == args.category, "invalid category")
    before, after = Path("/before/monarr.db"), Path("/after/monarr.db")
    review = Path("/candidate/trial-review.json")
    pins = [(before, args.before_sha256), (after, args.after_sha256), (review, args.review_sha256)]
    for path, expected in pins:
        pin(path, expected)
    for db in (before, after):
        require(not os.path.lexists(str(db) + ".cli.sock"), "daemon socket present")
    movie = json.loads(review.read_bytes())
    require(movie["status"] == "review only" and movie["requires_live_review"] is True,
            "unrecognized review")
    with closing(readonly(before)) as old, closing(readonly(after)) as new:
        result = compare(old, new, movie, args.category)
    for path, expected in pins:
        pin(path, expected)
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        reason = str(exc) if isinstance(exc, Hold) else type(exc).__name__
        raise SystemExit("HOLD " + reason) from None
