"""Read-only QNAP ZFS audit. Keep all restore points.

python3 -B scripts/verify_replacement_snapshots.py --dataset "$DATASET" --root "$MOUNTPOINT"

Optionally pipe a trusted pre-removal JSON array of {relative_path, ino, size_bytes}.
An exact path/inode/size witness counts logical bytes once across snapshots.
It does not prove exclusive block ownership, a restorable backup or space savings.
"""
import argparse
import json
import os
import re
import stat
import subprocess
import sys
from contextlib import contextmanager


def require(ok):
    if not ok:
        raise ValueError("unverified evidence")


def zfs_list(*args):
    raw = subprocess.check_output(
        ["/sbin/zfs", "list", "-Hp", *args], stderr=subprocess.DEVNULL, timeout=30)
    return [line.split("\t") for line in raw.decode().splitlines()]


def dataset_stats(dataset, root, fd):
    # QNAP can use legacy mounts. Check the actual mount, including its device.
    dev = os.fstat(fd).st_dev
    with open("/proc/self/mountinfo", encoding="utf-8") as table:
        mounts = [line.split(" - ", 1) for line in table if line.split()[4] == root]
    (mount, source), = mounts
    require(mount.split()[2:4] == [f"{os.major(dev)}:{os.minor(dev)}", "/"]
            and source.split()[:2] == ["zfs", dataset])
    fields = "name,mounted,used,available,referenced,usedbysnapshots"
    (name, mounted, used, free, referenced, snapshots), = zfs_list("-o", fields, dataset)
    require(name == dataset and mounted == "yes")
    return dict(used_bytes=int(used), available_bytes=int(free),
                referenced_bytes=int(referenced), used_by_snapshots_bytes=int(snapshots))


def manifest(dataset):
    result = {}
    rows = zfs_list("-t", "snapshot", "-o", "name,guid", "-d", "1", dataset)
    for full, guid in rows:
        owner, _, name = full.partition("@")
        require(owner == dataset and re.fullmatch(r"[A-Za-z0-9_:.+-]+", name)
                and name not in (".", "..", ".zfs") and name not in result and int(guid) > 0)
        result[name] = int(guid)
    return result


def baseline(rows):
    require(isinstance(rows, list))
    files, sizes = {}, {}
    for row in rows:
        require(isinstance(row, dict) and set(row) == {"relative_path", "ino", "size_bytes"})
        path, ino, size = row["relative_path"], row["ino"], row["size_bytes"]
        require(isinstance(path, str) and path.startswith("Public/") and path.isprintable()
                and "\\" not in path and all(p not in ("", ".", "..", ".zfs") for p in path.split("/")))
        require(type(ino) is int and ino > 0 and type(size) is int and size > 0)
        require(files.setdefault(path, ino) == ino and sizes.setdefault(ino, size) == size)
    return files, sizes


@contextmanager
def directory(start, parts, device=None):
    # Walk one component at a time. Never follow a symlink, even in a parent.
    fd = os.dup(start) if start is not None else os.open("/", os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in parts:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = child
            require(device is None or os.fstat(fd).st_dev == device)
        yield fd
    finally:
        os.close(fd)


def matches(root_fd, files, sizes, live):
    hits = set()
    device = os.fstat(root_fd).st_dev
    for path, ino in files.items():
        *parents, name = path.split("/")
        try:
            with directory(root_fd, parents, device) as parent:
                try:
                    info = os.stat(name, dir_fd=parent, follow_symlinks=False)
                except FileNotFoundError:
                    require(os.fstat(parent).st_nlink > 0)
                    continue  # Only an absent leaf counts as missing in the live tree.
        except FileNotFoundError:
            if live:
                raise
            continue  # A historical tree may predate the directory.
        require(stat.S_ISREG(info.st_mode) and info.st_dev == device)
        if info.st_ino == ino and info.st_size == sizes[ino]:
            hits.add(ino)
        else:
            require(not live)  # A reused live path is ambiguous.
    return hits


def audit(dataset, root, rows):
    require(re.fullmatch(r"[A-Za-z][A-Za-z0-9_.:-]*(/[A-Za-z0-9_][A-Za-z0-9_.:-]*)+", dataset))
    require(root.startswith("/") and all(re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]*", p)
                                          for p in root.split("/")[1:]))
    files, sizes = baseline(rows)
    held, snapshots = set(), []
    with directory(None, root.split("/")[1:]) as fd:
        stats = dataset_stats(dataset, root, fd)
        names = manifest(dataset)
        present = matches(fd, files, sizes, live=True)
        for name in names:
            count = None
            # QNAP's initialization checkpoint has no public library tree.
            if files and name != ":init:":
                with directory(fd, [".zfs", "snapshot", name]) as snap:
                    require(os.fstatvfs(snap).f_flag & os.ST_RDONLY)
                    found = matches(snap, files, sizes, live=False) - present
                    held.update(found)
                    count = len(found)
            snapshots.append(dict(name=dataset + "@" + name, held_originals=count))
        require(names == manifest(dataset) and present == matches(fd, files, sizes, live=True))
    return dict(retention="retain_all", dataset=dataset, **stats, snapshot_count=len(names),
                snapshots=snapshots, sampled_originals=len(sizes), live_originals=len(present),
                absent_originals=len(sizes) - len(present), held_originals=len(held) if files else None,
                held_logical_bytes=sum(sizes[i] for i in held) if files else None,
                held_physical_bytes=None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--root", required=True)
    args = parser.parse_args()
    try:
        data = "" if sys.stdin.isatty() else sys.stdin.read().strip()
        report = audit(args.dataset, args.root, json.loads(data) if data else [])
    except (OSError, ValueError, RecursionError, subprocess.SubprocessError):
        # Exception text can include a private path or a command's diagnostics.
        print(json.dumps({"error": "snapshot audit unverified", "retention": "retain_all"}))
        return 1
    print(json.dumps(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
