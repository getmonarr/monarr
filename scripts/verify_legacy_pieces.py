#!/usr/bin/env python3
"""Verify pre-revision hardlinks without modifying media or the Monarr database.

Mount the detached catalog at /input, private piece-evidence.json at /ownership,
live public tree at /data and the pinned ZFS snapshot's public tree at /previous.
Mount the two qBittorrent configuration trees at /current and /historical.
All six inputs must be read-only. Only /additional may contain output.

The inventory locates candidates. Authority comes from the original catalog
hash or an independent snapshot of both the payload and the original torrent.
Recheck the live stamp before accepting any resulting proof.
"""
import argparse
from contextlib import ExitStack, closing
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
import time

from reconcile_legacy_library import opened, stamp


class Hold(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise Hold(reason)


def token(st):
    dev, ino, size, change, modified = st
    return ":".join(map(str, (dev, ino, size, *divmod(change, 10**9), *divmod(modified, 10**9))))


def bdecode(data):
    """Decode metainfo without re-encoding the byte sequence identified by the info hash."""
    pos = 0
    info = None

    def read(depth):
        nonlocal pos, info
        require(depth < 64, "metadata_depth")
        tag = data[pos]
        pos += 1
        if tag == ord("i"):
            end = data.index(b"e", pos)
            number = data[pos:end]
            require(re.fullmatch(rb"0|-?[1-9][0-9]*", number), "metadata_integer")
            pos = end + 1
            return int(number)
        if tag in (ord("d"), ord("l")):
            value = {} if tag == ord("d") else []
            while data[pos] != ord("e"):
                key = read(depth + 1)
                if isinstance(value, dict):
                    require(isinstance(key, bytes) and key not in value, "metadata_key")
                    start = pos
                    value[key] = read(depth + 1)
                    if key == b"info" and depth == 0:
                        info = data[start:pos]
                else:
                    value.append(key)
            pos += 1
            return value
        end = data.index(b":", pos)
        raw = data[pos - 1:end]
        require(re.fullmatch(rb"0|[1-9][0-9]*", raw), "metadata_length")
        pos = end + 1 + int(raw)
        require(pos <= len(data), "metadata_short")
        return data[end + 1:pos]

    obj = read(0)
    require(pos == len(data) and isinstance(obj, dict), "metadata_format")
    return obj, info


def component(raw):
    part = raw.decode("utf-8")
    require(part not in ("", ".", "..") and not any(c in part for c in "/\\\0"), "unsafe_name")
    return part


def data_path(path):
    require(path.startswith("/data/") and os.path.normpath(path) == path, "unsafe_data_path")
    return path[len("/data/"):]


def manifest(root, entry, expected):
    name = entry["metainfo"]
    require(name.split("/")[1:] == ["BT_backup", expected + ".torrent"], "metadata_location")

    def decode(relative):
        with opened(root, relative) as (fd, st):
            require(0 < st[2] <= 32 * 2**20, "metadata_size")
            with os.fdopen(os.dup(fd), "rb") as f:
                raw = f.read(st[2])
            require(len(raw) == st[2] and stamp(os.fstat(fd)) == st, "metadata_changed")
            return bdecode(raw)

    doc, raw = decode(name)
    digest = hashlib.sha256(raw).hexdigest()
    require(hashlib.sha1(raw).hexdigest() == expected and digest == entry["info_sha256"],
            "metadata_binding")
    resume, _ = decode(name.removesuffix(".torrent") + ".fastresume")
    require(resume[b"info-hash"].hex() == expected and not resume.get(b"mapped_files"),
            "resume_binding")
    base = data_path(resume[b"save_path"].decode().rstrip("/"))
    info = doc[b"info"]
    require(info.get(b"meta version", 1) == 1, "unsupported_version")
    name = component(info.get(b"name.utf-8", info[b"name"]))
    multi = b"files" in info
    require(multi != (b"length" in info), "file_table")
    files, paths = [], set()
    size = 0
    for row in info.get(b"files", [info]):
        rel = [base, name]
        if multi:
            parts = row.get(b"path.utf-8", row[b"path"])
            require(isinstance(parts, list) and parts, "file_path")
            rel.extend(map(component, parts))
        path = "/".join(rel)
        n = row[b"length"]
        require(type(n) is int and n >= 0 and path not in paths, "file_table")
        require(not path.startswith("Library/") and not set(row.get(b"attr", b"")) & set(b"lp"),
                "unsupported_file")
        paths.add(path)
        files.append((size, n, path))
        size += n
    length = info[b"piece length"]
    pieces = info[b"pieces"]
    require(type(length) is int and length > 0 and isinstance(pieces, bytes)
            and len(pieces) == 20 * ((size + length - 1) // length), "piece_table")
    return files, length, pieces, digest


def check_span(open_file, idx, files, length, pieces):
    """Hash each complete intersecting piece, including bytes from other files."""
    offset, size, _ = files[idx]
    start = offset // length * length
    stop = min(sum(n for _, n, _ in files), ((offset + size + length - 1) // length) * length)
    cursor, media_bytes = start, 0
    sha, piece = hashlib.sha256(), hashlib.sha1()
    for i, (at, n, path) in enumerate(files):
        if n == 0 or at + n <= start or at >= stop:
            continue
        fd, st = open_file("/data", path)
        require(st[2] == n and at <= cursor < at + n, "piece_extent")
        while cursor < min(at + n, stop):
            amount = min(2**20, length - cursor % length, at + n - cursor, stop - cursor)
            data = os.pread(fd, amount, cursor - at)
            require(len(data) == amount, "short_read")
            piece.update(data)
            if i == idx:
                sha.update(data)
                media_bytes += amount
            where = 20 * (cursor // length)
            cursor += amount
            if cursor == stop or cursor % length == 0:
                require(piece.digest() == pieces[where:where + 20], "piece_mismatch")
                piece = hashlib.sha1()
    require(cursor == stop and media_bytes == size, "incomplete_span")
    return sha.digest()


def verify(item, row, previous):
    key, path, size, dev, ino, root, original = row
    require(path.startswith("/data/Library/") and root and path.startswith(root.rstrip("/") + "/"),
            "outside_owner")
    require(ino > 0 and dev > 0 and size > 0 and item["path"] == path, "catalog_identity")
    require(len(item["current"]) == 1, "ambiguous_manifest")
    cur = item["current"][0]
    h = cur["hash"]
    require(re.fullmatch("[a-f0-9]{40}", h), "invalid_hash")
    prior = None
    if original:
        require(original.lower() == h, "source_conflict")
    else:
        require(len(item["historical"]) == 1, "no_independent_source")
        prior = item["historical"][0]
        require(prior["hash"] == h and prior["index"] == cur["index"], "snapshot_binding")
    files, length, pieces, identity = manifest("/current", cur, h)
    idx = cur["index"]
    require(type(idx) is int and 0 <= idx < len(files), "slot_index")
    _, n, alias = files[idx]
    require(n == size and alias == data_path(cur["path"]), "slot_identity")
    if prior:
        old = manifest("/historical", prior, h)
        require(old == (files, length, pieces, identity), "snapshot_manifest")

    with ExitStack() as stack:
        handles = {}

        def get(base, rel):
            if (base, rel) not in handles:
                handles[base, rel] = stack.enter_context(opened(base, rel))
            return handles[base, rel]

        _, live = get("/data", data_path(path))
        _, payload = get("/data", alias)
        require(live[:3] == (dev, ino, size) and live == payload, "hardlink_changed")
        snap = None
        if prior:
            ref, snap = get("/previous", alias)
            require(snap[0] != dev and snap[1:3] == (ino, size), "snapshot_identity")
        if previous and previous == (token(live), token(snap) if snap else None):
            return None
        digest = check_span(get, idx, files, length, pieces)
        if prior:
            with os.fdopen(os.dup(ref), "rb") as f:
                require(hashlib.file_digest(f, "sha256").digest() == digest, "snapshot_mismatch")
        for (base, rel), (fd, initial) in handles.items():
            with opened(base, rel) as (_, fresh):
                require(initial == stamp(os.fstat(fd)) == fresh, "changed_during_read")
        return (key, digest, dev, ino, size, live[4], live[3], token(live), token(snap) if snap else None,
                "snapshot_alias" if prior else "catalog_hash", int(time.time()), h, idx, alias, identity)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-guid", required=True)
    parser.add_argument("--db", type=Path, default=Path("/input/monarr.db"))
    parser.add_argument("--evidence", type=Path, default=Path("/ownership/piece-evidence.json"))
    parser.add_argument("--state", type=Path, default=Path("/additional/supplemental.db"))
    parser.add_argument("--limit", type=int, help="maximum new files to hash this run")
    args = parser.parse_args()
    require(args.source_guid.isdigit() and (args.limit is None or args.limit > 0), "arguments")
    require(args.state.parent.resolve() == Path("/additional") and not args.state.is_symlink()
            and args.state.parent.stat().st_mode & 0o077 == 0, "private_state")
    for location in (args.db, args.evidence, "/data", "/previous", "/current", "/historical"):
        require(os.statvfs(location).f_flag & os.ST_RDONLY, "read_only_required")
        require(Path(location).resolve() == Path(location), "symlink_input")
    for suffix in ("-wal", "-shm", "-journal", ".cli.sock"):
        require(not os.path.lexists(str(args.db) + suffix), "detached_required")
    with open("/additional/run.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run(args)


def run(args):
    with open(args.db, "rb") as f:
        catalog = hashlib.file_digest(f, "sha256").hexdigest()
    evidence = args.evidence.read_bytes()
    binding = (catalog, hashlib.sha256(evidence).hexdigest(), args.source_guid)
    items = json.loads(evidence)["items"]
    require(len(items) == len({i["id"] for i in items}), "duplicate_input")
    with closing(sqlite3.connect(args.db.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        db.execute("PRAGMA temp_store=MEMORY")
        db.execute("PRAGMA query_only=ON")
        require(not db.execute("SELECT 1 FROM catalog_items WHERE kind NOT IN ('tv','movie') OR kind IS NULL LIMIT 1").fetchone(), "catalog_scope")
        entries = {r[0]: r for r in db.execute("""
            SELECT f.id, f.path, f.size_bytes, f.dev, f.ino, c.root_path, f.source_info_hash
            FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
            WHERE f.superseded=0 AND NOT EXISTS
                (SELECT 1 FROM media_file_revisions r WHERE r.media_file_id=f.id)""")}
    with closing(sqlite3.connect(args.state)) as out:
        out.executescript("""
            CREATE TABLE IF NOT EXISTS source(catalog TEXT, inventory TEXT, guid TEXT);
            CREATE TABLE IF NOT EXISTS verified(
                media_file_id TEXT PRIMARY KEY, sha256 BLOB NOT NULL CHECK(length(sha256)=32),
                dev INTEGER, ino INTEGER, size_bytes INTEGER, mtime_ns INTEGER, ctime_ns INTEGER,
                stat_token TEXT, snapshot_token TEXT, source TEXT, verified_at INTEGER,
                info_hash TEXT, file_index INTEGER, payload_path TEXT, metainfo_sha256 TEXT);
            CREATE TABLE IF NOT EXISTS holds(media_file_id TEXT PRIMARY KEY, reason TEXT);
        """)
        with out:
            if not out.execute("SELECT 1 FROM source").fetchone():
                out.execute("INSERT INTO source VALUES (?,?,?)", binding)
            require(out.execute("SELECT * FROM source").fetchall() == [binding], "input_changed")
        done = {k: (a, b) for k, a, b in out.execute(
            "SELECT media_file_id,stat_token,snapshot_token FROM verified")}
        new = attempted = 0
        for item in sorted(items, key=lambda x: (x["id"] not in done, x["size_bytes"], x["id"])):
            key = item["id"]
            if key not in done and args.limit is not None and attempted >= args.limit:
                break
            try:
                if key not in done and (entries[key][-1] or item["historical"]):
                    attempted += 1
                result = verify(item, entries[key], done.get(key))
                if result is None:
                    continue
            except (Hold, OSError, ValueError, TypeError, KeyError, IndexError, AttributeError, OverflowError) as exc:
                reason = str(exc) if isinstance(exc, Hold) else "invalid_or_unavailable"
                with out:
                    out.execute("DELETE FROM verified WHERE media_file_id=?", (key,))
                    out.execute("INSERT OR REPLACE INTO holds VALUES (?,?)", (key, reason))
                continue
            with out:
                out.execute("INSERT OR REPLACE INTO verified VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", result)
                out.execute("DELETE FROM holds WHERE media_file_id=?", (key,))
            new += 1
            if new % 25 == 0:
                print(json.dumps(dict(new=new)), flush=True)
        print(json.dumps(dict(new=new, verified=out.execute("SELECT count(*) FROM verified").fetchone()[0],
                              holds=dict(out.execute("SELECT reason,count(*) FROM holds GROUP BY reason")))))


if __name__ == "__main__":
    try:
        main()
    except Hold as exc:
        sys.exit("Verification stopped: " + str(exc))
    except (OSError, ValueError, KeyError, TypeError, sqlite3.Error):
        sys.exit("Verification stopped. Check the input mounts and private state.")
