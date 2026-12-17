#!/usr/bin/env python3
"""Private physical diagnostics for a TV catalog root that's a directory link.

Mount /input, /ledger, /live and /reference read-only as in reconcile_legacy_library.
Only /aliases is writable. The results are deliberately separate from revision
evidence. They never rebind a catalog owner, release a job, or authorize adoption.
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
import sys
import time

from reconcile_legacy_library import compare, stamp

PREFIX = "/data/Library/"
TREES = ("/live", "/reference")


def require(ok, reason):
    if not ok:
        raise SystemExit(reason)


def parts(path):
    require(path.startswith(PREFIX) and "\\" not in path, "outside_library")
    chunks = path[len(PREFIX):].split("/")
    require(all(s not in ("", ".", "..") for s in chunks), "unsafe_component")
    return chunks


@contextlib.contextmanager
def directory(tree, chunks):
    with contextlib.ExitStack() as exits:
        parent = None
        for name in [tree, *chunks]:
            fd = os.open(name, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW, dir_fd=parent)
            exits.callback(os.close, fd)
            parent = fd
        yield parent


def read_root(tree, root):
    # Inspect the final link as data. Never open the alias or follow a link.
    path = parts(root)
    with directory(tree, path[:-1]) as parent:
        before = os.stat(path[-1], dir_fd=parent, follow_symlinks=False)
        require(stat.S_ISLNK(before.st_mode), "expected_directory_link")
        target = os.readlink(path[-1], dir_fd=parent)
        require(stamp(before) == stamp(os.stat(path[-1], dir_fd=parent, follow_symlinks=False)),
                "changed_root_link")
    remaining = target.split("/")
    resolved = path[:-1]
    while remaining and remaining[0] == "..":
        require(resolved, "escaping_link")
        resolved.pop()
        remaining.pop(0)
    require(remaining, "empty_target")
    canonical = PREFIX + "/".join(resolved + remaining)
    with directory(tree, parts(canonical)) as dest:
        return target, canonical, stamp(before), stamp(os.fstat(dest))


def checked_root(root):
    a, b = (read_root(tree, root) for tree in TREES)
    require(a[:2] == b[:2] and a[2][1] == b[2][1] and a[3][1] == b[3][1]
            and a[2][0] != b[2][0] and a[3][0] != b[3][0], "link_or_target_mismatch")
    return a, b


def direct_stamps(path):
    # Some legacy entries can be statted but fail to open. Keep those on
    # hold separately without relaxing compare()'s no-follow read checks.
    chunks = parts(path)
    checked = []
    for tree in TREES:
        with directory(tree, chunks[:-1]) as parent:
            st = os.stat(chunks[-1], dir_fd=parent, follow_symlinks=False)
            require(stat.S_ISREG(st.st_mode), "nonregular_target")
            checked.append(stamp(st))
    return checked


def check_file(path, identity, fingerprint):
    live, snap = direct_stamps(path)
    require(live[:3] == identity and live[0] != snap[0] and live[1:3] == snap[1:3]
            and live[4] == snap[4], "direct_identity_changed")
    require(fingerprint == ":".join(map(str, (*identity, live[4] // 10**9))),
            "cache_identity_changed")
    return [live, snap]


def inventory(db):
    require(not db.execute("SELECT 1 FROM catalog_items WHERE kind NOT IN ('movie','tv') "
                           "OR kind IS NULL LIMIT 1").fetchone(), "unexpected_catalog_scope")
    episodes = set(db.execute("SELECT catalog_item_id,id FROM catalog_nodes WHERE node_kind='episode'"))
    selected, nodes, used, files = [], set(), set(), set()
    for aid, owner, root, alias, size, raw, fp in db.execute("""
        SELECT a.id,a.catalog_item_id,c.root_path,a.path,a.size_bytes,d.node_ids_json,d.mediainfo_fingerprint
        FROM media_files a JOIN catalog_items c ON c.id=a.catalog_item_id
        JOIN media_file_details d ON d.media_file_id=a.id
        WHERE c.kind='tv' AND a.superseded=0 AND a.dev=0 AND a.ino=0 AND a.source_info_hash IS NULL
          AND d.mediainfo_fingerprint IS NOT NULL ORDER BY a.size_bytes,a.id"""):
        parts(alias)
        require(alias.startswith(root + "/") and size > 0, "alias_not_owned")
        roots = checked_root(root)
        direct = roots[0][1] + alias[len(root):]
        require(not direct.startswith(root + "/"), "unexpected_direct_scope")
        matches = db.execute("""
            SELECT f.id,f.dev,f.ino FROM media_files f JOIN media_file_details d ON d.media_file_id=f.id
            WHERE f.path=? AND f.catalog_item_id=? AND f.size_bytes=? AND f.superseded=0
              AND f.dev>0 AND f.ino>0 AND f.source_info_hash IS NULL
              AND d.mediainfo_fingerprint=? AND d.node_ids_json='[]'""",
            (direct, owner, size, fp)).fetchall()
        require(len(matches) == 1, "no_unique_direct_record")
        did, dev, ino = matches[0]
        require(db.execute("""SELECT count(*) FROM media_files
                    WHERE path IN (?,?) OR (dev=? AND ino=?)""",
                           (direct, alias, dev, ino)).fetchone()[0] == 2, "other_mapping")
        for key, path, device, inode in ((aid, alias, 0, 0), (did, direct, dev, ino)):
            require(key not in used and db.execute("""
                SELECT 1 FROM primary_ledger.plan WHERE id=? AND owner=? AND root=? AND path=?
                AND size=? AND dev=? AND ino=?""", (key, owner, root, path, size, device, inode)).fetchone(),
                    "primary_mapping_changed")
            used.add(key)
        ids = json.loads(raw)
        require(isinstance(ids, list) and ids, "missing_episode")
        for node in ids:
            key = (owner, node)
            require(key in episodes and key not in nodes, "ambiguous_episode")
            nodes.add(key)
        require((dev, ino) not in files, "duplicate_physical_file")
        files.add((dev, ino))
        stamps = check_file(direct, (dev, ino, size), fp)
        selected.append((aid, did, owner, root, alias, direct, ids, dev, ino, size, roots, stamps))
    return selected


def run(args):
    os.umask(0o077)
    os.nice(12)
    for path in (*TREES, "/input", "/ledger"):
        require(os.statvfs(path).f_flag & os.ST_RDONLY, "input_not_read_only")
    require(args.source_guid.isdecimal() and args.limit >= 0 and args.expected > 0, "invalid_arguments")
    lock = open("/aliases/alias.lock", "a")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    wal = Path("/input/monarr.db-wal")
    require(not wal.exists() or wal.stat().st_size == 0, "uncheckpointed_input")
    with open("/input/monarr.db", "rb") as stream:
        catalog = hashlib.file_digest(stream, "sha256").hexdigest()
    db = sqlite3.connect("file:/input/monarr.db?mode=ro&immutable=1", uri=True)
    db.execute("PRAGMA temp_store=MEMORY")
    db.execute("ATTACH DATABASE 'file:/ledger/results.db?mode=ro' AS primary_ledger")
    db.execute("PRAGMA query_only=ON")
    require(db.execute("SELECT catalog,guid FROM primary_ledger.source").fetchall()
            == [(catalog, args.source_guid)], "primary_source_mismatch")
    plan = inventory(db)
    db.close()
    require(len(plan) == args.expected, "unexpected_alias_count")
    encoded = json.dumps(plan, separators=(",", ":"))
    out = sqlite3.connect("/aliases/physical-only.db")
    out.executescript("""
        CREATE TABLE IF NOT EXISTS diagnostic(catalog TEXT,guid TEXT,inventory TEXT);
        CREATE TABLE IF NOT EXISTS comparisons(
          alias_id TEXT PRIMARY KEY,direct_id TEXT UNIQUE NOT NULL,dev INTEGER,ino INTEGER,
          outcome TEXT NOT NULL,physical_digest BLOB,finished INTEGER,
          CHECK((outcome='matched' AND physical_digest IS NOT NULL AND length(physical_digest)=32)
             OR (outcome IN ('live_open_enoent','reference_open_enoent') AND physical_digest IS NULL)),
          UNIQUE(dev,ino));
    """)
    identity = (catalog, args.source_guid, encoded)
    if not out.execute("SELECT 1 FROM diagnostic").fetchone():
        require(not out.execute("SELECT 1 FROM comparisons").fetchone(), "missing_inventory")
        with out:
            out.execute("INSERT INTO diagnostic VALUES(?,?,?)", identity)
    require(out.execute("SELECT * FROM diagnostic").fetchall() == [identity], "inventory_changed")
    done = set(out.execute("SELECT alias_id,direct_id,dev,ino FROM comparisons"))
    require(done <= {(r[0],r[1],r[7],r[8]) for r in plan}, "unrecognized_comparison")
    good = out.execute("SELECT count(*) FROM comparisons WHERE outcome='matched'").fetchone()[0]
    added = 0
    for aid, did, _, root, _, direct, _, dev, ino, size, roots, stamps in plan:
        if (aid, did, dev, ino) in done:
            continue
        if args.limit and added == args.limit:
            break
        require(checked_root(root) == roots and direct_stamps(direct) == stamps,
                "identity_changed_before_comparison")
        result, digest, live, ref = compare(direct, size, ino, dev)
        require(checked_root(root) == roots and direct_stamps(direct) == stamps,
                "identity_changed_during_comparison")
        if result == "matched":
            require([json.loads(live), json.loads(ref)] == [list(s) for s in stamps],
                    "stamp_mismatch")
            good += 1
        else:
            result = {"missing": "live_open_enoent", "no_reference": "reference_open_enoent"}.get(result)
            require(result and digest is None, "physical_comparison_failed")
        with out:
            out.execute("INSERT INTO comparisons VALUES(?,?,?,?,?,?,?)",
                        (aid, did, dev, ino, result, digest, int(time.time())))
        added += 1
        held = len(done) + added - good
        if added % 10 == 0:
            print(json.dumps(dict(physical_only=good, held=held, planned=len(plan))), flush=True)
    print(json.dumps(dict(physical_only=good, held=len(done)+added-good, planned=len(plan), added=added,
                          adopted=0, subtitle_jobs_changed=0)), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-guid", required=True)
    parser.add_argument("--expected", type=int, required=True)
    parser.add_argument("--limit", type=int, default=0, help="Maximum new comparisons (0 for all)")
    try:
        run(parser.parse_args())
    except Exception as error:
        sys.exit("diagnostic_failed: " + type(error).__name__)
