#!/usr/bin/env python3
"""Read-only, independent Unix payload inventory. Treat the JSON as private metadata."""
import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import json
import os
import re
import stat
import sys

MARKER = b".monarr-storage-pool"
MAX_REPORT = 128 * 1024 * 1024


def require(condition):
    if not condition:
        raise ValueError("unverified inventory")


@contextmanager
def opened(name, parent=None, directory=False):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    if directory:
        flags |= os.O_DIRECTORY
    fd = os.open(name, flags, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def stamp(s):
    # Link creation can legitimately change ctime and link count between
    # audits. Changes *during* a single inventory invalidate the snapshot.
    return (s.st_dev, s.st_ino, s.st_mode, s.st_uid, s.st_size,
            s.st_nlink, s.st_mtime_ns, s.st_ctime_ns)


def inventory(root, salt):
    def tag(kind, data):
        return hashlib.sha256(salt + kind + b"\0" + data).hexdigest()

    def identity(meta):
        return tag(b"identity", f"{meta.st_dev}/{meta.st_ino}".encode())

    def visit(directory, prefix, snapshot, hashing):
        before = stamp(os.fstat(directory))
        for raw in os.listdir(directory):
            name = os.fsencode(raw)
            path = prefix + name
            info = os.stat(name, dir_fd=directory, follow_symlinks=False)
            require(info.st_dev == device and info.st_uid == os.geteuid() and not info.st_mode & 0o022)
            snapshot[path] = stamp(info)
            if name.lower() == MARKER:
                require(path == MARKER and stat.S_ISREG(info.st_mode) and info.st_nlink == 1)
                with opened(name, directory) as fd:
                    require(stamp(os.fstat(fd)) == snapshot[path])
                    marker = os.read(fd, 65)
                    require(len(marker) == info.st_size and re.fullmatch(b"[0-9a-f]{32}([0-9a-f]{32})?", marker))
                    markers.add(tag(b"pool", marker[:32]))
                continue
            if stat.S_ISDIR(info.st_mode):
                with opened(name, directory, True) as child:
                    require(stamp(os.fstat(child)) == snapshot[path])
                    visit(child, path + b"/", snapshot, hashing)
                continue
            require(stat.S_ISREG(info.st_mode))
            if not hashing:
                continue
            inode = identity(info)
            links[inode] += 1
            if inode not in contents:
                digest = hashlib.sha256()
                remaining = info.st_size
                with opened(name, directory) as fd:
                    require(stamp(os.fstat(fd)) == snapshot[path])
                    while remaining:
                        block = os.read(fd, min(remaining, 256 * 1024))
                        require(block)
                        digest.update(block)
                        remaining -= len(block)
                    require(not os.read(fd, 1) and stamp(os.fstat(fd)) == snapshot[path])
                contents[inode] = tag(b"content", digest.digest()), snapshot[path]
            content, original = contents[inode]
            require(original == snapshot[path])
            entries.append([tag(b"name", path), inode, info.st_size, content])
        require(stamp(os.fstat(directory)) == before)

    entries, contents, links, markers = [], {}, Counter(), set()
    first, second = {}, {}
    require(root and ".." not in root.split(os.path.sep))
    root = os.path.abspath(root)
    require(os.path.realpath(root) != os.path.sep)
    with opened(root, directory=True) as directory:
        meta = os.fstat(directory)
        require(meta.st_uid == os.geteuid() and not meta.st_mode & 0o022)
        device = meta.st_dev
        visit(directory, b"", first, True)
        visit(directory, b"", second, False)
        require(first == second and len(markers) <= 1)
        require(stamp(os.stat(root, follow_symlinks=False)) == stamp(meta))
    # Every name of every physical file must be visible to this scan.
    require(all(links[i] == record[1][5] for i, record in contents.items()))
    return identity(meta), next(iter(markers), None), sorted(entries)


def summary(salt, root, marker, entries, preserved):
    files = {}
    seen = set()
    for name, inode, size, content in entries:
        require(name not in seen and files.setdefault(inode, (size, content)) == (size, content))
        seen.add(name)
    duplicates = len(files) - len(set(files.values()))
    report = dict(format=1, salt=salt.hex(), root=root, marker=marker, entries=entries,
                  physical_files=len(files), names=len(entries), duplicate_files=duplicates,
                  extra_aliases=len(entries) - len(files), logical_bytes=sum(size for size, _ in files.values()),
                  incumbents_preserved=preserved, ok=not duplicates and preserved)
    # Detect accidental edits. Operators retain the original in a trusted
    # location. This checksum is not an authority signature.
    report["checksum"] = hashlib.sha256(canonical(report)).hexdigest()
    return report


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def unique_fields(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs))
    return result


def baseline(source):
    with opened(source) as fd:
        meta = os.fstat(fd)
        require(stat.S_ISREG(meta.st_mode) and 0 < meta.st_size <= MAX_REPORT
                and meta.st_uid == os.geteuid() and not meta.st_mode & 0o077 and meta.st_nlink == 1)
        with os.fdopen(fd, "rb", closefd=False) as handle:
            raw = handle.read(meta.st_size + 1)
        require(len(raw) == meta.st_size and stamp(os.fstat(fd)) == stamp(meta))
    report = json.loads(raw, object_pairs_hook=unique_fields)
    require(type(report) is dict and type(report["entries"]) is list)
    token = re.compile(r"[0-9a-f]{64}").fullmatch
    require(token(report["salt"]) and token(report["root"]))
    require(report["marker"] is None or token(report["marker"]))
    for row in report["entries"]:
        require(type(row) is list and len(row) == 4)
        name, inode, size, content = row
        require(token(name) and token(inode) and type(size) is int and size >= 0 and token(content))
    expected = summary(bytes.fromhex(report["salt"]), report["root"], report["marker"], report["entries"], True)
    require(expected["ok"] and canonical(report) == canonical(expected))
    return report


def audit(root, prior):
    salt = os.urandom(32) if prior is None else bytes.fromhex(prior["salt"])
    identity, marker, entries = inventory(root, salt)
    preserved = True
    if prior is not None:
        current = {row[0]: row for row in entries}
        preserved = (prior["root"] == identity and prior["marker"] in (None, marker)
                     and all(current.get(row[0]) == row for row in prior["entries"]))
    return summary(salt, identity, marker, entries, preserved)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", required=True, help="Quiescent candidate or enrolled Unix pool")
    parser.add_argument("--compare", help="Private JSON from the first inventory, kept outside the pool")
    args = parser.parse_args()
    try:
        prior = baseline(args.compare) if args.compare is not None else None
        result = audit(args.root, prior)
        output = canonical(result)
        require(len(output) + 1 <= MAX_REPORT)
    except (OSError, ValueError, TypeError, KeyError, AttributeError, RecursionError, OverflowError):
        print('{"ok":false,"error":"inventory_or_baseline_unverified"}')
        return 1
    print(output.decode("ascii"))
    return 0 if result["ok"] else 2


if __name__ == "__main__":
    sys.exit(main())
