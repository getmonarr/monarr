#!/usr/bin/env python3
"""Read-only comparison of a private, detached Monarr catalog and an older ZFS snapshot.

Mount live and reference Library trees read-only at /live and /reference.
The input must be an independently checked, offline copy without pending WAL.
The operator must pin the original ZFS snapshot GUID before launching the job.
Only evidence is written. Applying a revision requires a new live identity check.
"""
import argparse
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import stat
import time


def stamp(s):
    return (s.st_dev, s.st_ino, s.st_size, s.st_ctime_ns, s.st_mtime_ns)


@contextlib.contextmanager
def opened(root, relative):
    parts = relative.split("/")
    if any(x in ("", ".", "..") for x in parts):
        raise ValueError("unsafe path")
    with contextlib.ExitStack() as stack:
        parent = None
        for i, part in enumerate([root, *parts]):
            directory = i < len(parts)
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
            fd = os.open(part, flags | (os.O_DIRECTORY if directory else 0), dir_fd=parent)
            stack.callback(os.close, fd)
            parent = fd
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError("nonregular")
        yield fd, stamp(st)


def compare(path, size, ino, dev):
    if not path.startswith("/data/Library/") or size <= 0 or not ino or not dev:
        return "invalid_identity", None, None, None
    rel = path[len("/data/Library/"):]
    with contextlib.ExitStack() as stack:
        try:
            lf, a = stack.enter_context(opened("/live", rel))
        except FileNotFoundError:
            return "missing", None, None, None
        if a[:3] != (dev, ino, size):
            return "live_identity", None, None, None
        try:
            rf, b = stack.enter_context(opened("/reference", rel))
        except FileNotFoundError:
            return "no_reference", None, None, None
        if a[0] == b[0] or b[1:3] != (ino, size):
            return "reference_identity", None, None, None
        reference, live = hashlib.sha256(), hashlib.sha256()
        for fd, digest in ((rf, reference), (lf, live)):
            length = 0
            while buf := os.read(fd, 2**20):
                digest.update(buf)
                length += len(buf)
                if length > size:
                    return "changed", None, None, None
            if length != size:
                return "short_read", None, None, None
        _, again = stack.enter_context(opened("/live", rel))
        if again != a or stamp(os.fstat(lf)) != a or stamp(os.fstat(rf)) != b:
            return "changed", None, None, None
        if reference.digest() != live.digest():
            return "mismatch", None, None, None
        return "matched", reference.digest(), json.dumps(a), json.dumps(b)


def status(out):
    groups = dict(out.execute("SELECT result,count(*) FROM checks GROUP BY result"))
    good = groups.get("matched", 0)
    size, duration = out.execute("SELECT coalesce(sum(size),0),coalesce(sum(seconds),0) FROM checks WHERE result='matched'").fetchone()
    remaining = 1000 - good % 1000
    future = out.execute("""SELECT count(*),coalesce(sum(size),0) FROM
      (SELECT size FROM plan WHERE id NOT IN (SELECT id FROM checks)
      ORDER BY seq LIMIT ?)""", (remaining,)).fetchone()
    recent, elapsed = out.execute("""SELECT coalesce(sum(size),0),coalesce(sum(seconds),0) FROM
        (SELECT size, seconds FROM checks WHERE result='matched' ORDER BY seq DESC LIMIT 200)""").fetchone()
    rate = recent / elapsed if elapsed else 0
    return dict(verified=good, reviewed=sum(groups.values()), results=groups,
                planned=out.execute("SELECT count(*) FROM plan").fetchone()[0],
                matched_bytes=size, comparison_seconds=round(duration, 2),
                last_update=out.execute("SELECT max(finished) FROM checks").fetchone()[0],
                recent_mib_s=round(rate / 2**20, 2), next_milestone=good+remaining,
                eta_seconds=round(future[1]/rate) if rate and future[0]>=remaining else None)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--status", action="store_true")
    parser.add_argument("--source-guid")
    args = parser.parse_args()
    if args.status:
        with sqlite3.connect("file:/ledger/results.db?mode=ro", uri=True) as out:
            print(json.dumps(status(out)))
        return
    os.nice(12)
    lock = open("/ledger/run.lock", "a")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    if not args.source_guid or not args.source_guid.isdigit():
        raise SystemExit("supply the pinned reference snapshot GUID")
    for p in ("/live", "/reference", "/input"):
        if not os.statvfs(p).f_flag & os.ST_RDONLY:
            raise SystemExit("inputs must be read-only")
    if os.stat("/live").st_dev == os.stat("/reference").st_dev:
        raise SystemExit("reference must be independent")
    wal = Path("/input/monarr.db-wal")
    if wal.exists() and wal.stat().st_size:
        raise SystemExit("uncheckpointed input")
    with open("/input/monarr.db", "rb") as f:
        catalog = hashlib.file_digest(f, "sha256").hexdigest()
    source = sqlite3.connect("file:/input/monarr.db?mode=ro&immutable=1", uri=True)
    source.execute("PRAGMA temp_store=MEMORY")
    if source.execute("SELECT count(*) FROM catalog_items WHERE kind NOT IN ('tv','movie') OR kind IS NULL").fetchone()[0]:
        raise SystemExit("requires a TV and movie only scope")
    out = sqlite3.connect("/ledger/results.db", timeout=20)
    out.executescript("""
      CREATE TABLE IF NOT EXISTS source(catalog TEXT, guid TEXT);
      CREATE TABLE IF NOT EXISTS plan(seq INTEGER PRIMARY KEY,id TEXT NOT NULL UNIQUE,owner TEXT,path TEXT,size INTEGER,ino INTEGER,dev INTEGER,root TEXT);
      CREATE TABLE IF NOT EXISTS checks(seq INTEGER PRIMARY KEY,id TEXT NOT NULL UNIQUE,result TEXT,
         size INTEGER,sha256 BLOB,live_stamp TEXT,reference_stamp TEXT,seconds REAL,finished INTEGER);
      CREATE INDEX IF NOT EXISTS result_status ON checks(result,seq);
    """)
    identity = (catalog, args.source_guid)
    if out.execute("SELECT count(*) FROM source").fetchone()[0] == 0:
        with out:
            out.execute("INSERT INTO source VALUES (?,?)",identity)
            out.executemany("INSERT INTO plan(id,owner,path,size,ino,dev,root) VALUES (?,?,?,?,?,?,?)",
                source.execute("""SELECT f.id,f.catalog_item_id,f.path,f.size_bytes,f.ino,f.dev,c.root_path
                    FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                    WHERE f.superseded=0 AND NOT EXISTS
                      (SELECT 1 FROM media_file_revisions r WHERE r.media_file_id=f.id)
                    ORDER BY f.size_bytes,f.id"""))
    if out.execute("SELECT * FROM source").fetchall() != [identity]:
        raise SystemExit("source changed")
    rows = out.execute("SELECT * FROM plan WHERE id NOT IN (SELECT id FROM checks) ORDER BY seq").fetchall()
    done = out.execute("SELECT count(*) FROM checks WHERE result='matched'").fetchone()[0]
    for seq, item, _, path, size, ino, dev, root in rows:
        start = time.monotonic()
        try:
            if not root or not (path == root or path.startswith(root.rstrip("/")+"/")):
                result = ("outside_owner", None, None, None)
            else:
                result = compare(path, size, ino, dev)
        except (OSError, ValueError) as exc:
            result = ("io_"+str(getattr(exc, "errno", "unsafe")), None, None, None)
        with out:
            out.execute("INSERT INTO checks VALUES(?,?,?,?,?,?,?,?,?)",
                (seq,item,result[0],size,*result[1:],time.monotonic()-start,int(time.time())))
        if result[0] == "matched":
            done += 1
            if done == 1 or done % 100 == 0:
                print(json.dumps(status(out)), flush=True)
    print(json.dumps(status(out)), flush=True)


if __name__ == "__main__":
    main()
