"""Restore a stopped Monarr profile. The caller holds the deployment lock and has excluded writers.

The manifest digest is held by the activating process, separately from the backup.
Every replacement is checked before changing any destination or WAL. Renames are
atomic per file. The service must remain stopped until the whole set verifies.
"""
from contextlib import ExitStack
import hashlib
import os
from pathlib import Path
import shutil
import stat
import tempfile


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def regular(path):
    try:
        meta = path.lstat()
    except FileNotFoundError:
        return False
    if not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1:
        raise RuntimeError("Expected a regular file with exactly one link")
    return True


def check(path, expected):
    if not regular(path) or digest(path) != expected:
        raise RuntimeError(f"Missing or damaged rollback file {path.name}")


def destinations(data, mounted_key):
    paths = {
        "monarr.db": data / "monarr.db",
        "telemetry.db": data / "telemetry.db",
        "data.vault.key": data / ".vault.key",
    }
    if mounted_key and Path(mounted_key) != paths["data.vault.key"]:
        paths["mounted.vault.key"] = Path(mounted_key)
    if len(set(paths.values())) != len(paths):
        raise RuntimeError("Duplicate rollback destination")
    return paths


def restore(backup, manifest_sha, data, mounted_key=""):
    if data.is_symlink() or backup.is_symlink() or not data.is_dir() or not backup.is_dir():
        raise RuntimeError("Missing or redirected rollback directory")
    manifest = backup / "manifest.tsv"
    check(manifest, manifest_sha)
    targets = destinations(data, mounted_key)
    entries = {}
    for row in manifest.read_text(encoding="utf-8").splitlines():
        expected, name, destination = row.split("\t")
        if name in entries or targets.get(name) != Path(destination):
            raise RuntimeError("Unexpected or duplicate rollback destination")
        check(backup / name, expected)
        entries[name] = expected
    if "monarr.db" not in entries or (mounted_key and Path(mounted_key) not in
                                     {targets[name] for name in entries}):
        raise RuntimeError("Incomplete rollback manifest")
    with ExitStack() as stack:
        staged = {}
        preserve = []
        for name, target in targets.items():
            present = regular(target)
            if name not in entries:
                if regular(backup / name):
                    raise RuntimeError("Backup file was omitted from the manifest")
                if present:
                    preserve.append(target)
                continue
            expected = entries[name]
            if present and digest(target) == expected:
                continue
            # A sibling directory keeps the rename on one filesystem even for
            # separately mounted keys. Preserve owner and mode, including on root runs.
            folder = stack.enter_context(tempfile.TemporaryDirectory(prefix=".restore-", dir=target.parent))
            temp = Path(folder) / name
            source = backup / name
            shutil.copy2(source, temp)
            st = source.stat()
            if (temp.stat().st_uid, temp.stat().st_gid) != (st.st_uid, st.st_gid):
                os.chown(temp, st.st_uid, st.st_gid)
            with temp.open("rb") as file:
                os.fsync(file.fileno())
            check(temp, expected)
            staged[target] = temp

        # No sidecar from the candidate may be replayed against the previous
        # database. Keep failed-run remnants private and out of the old profile.
        for name in ("monarr.db", "telemetry.db"):
            for suffix in ("-wal", "-shm", "-journal"):
                sidecar = data / (name + suffix)
                if regular(sidecar):
                    preserve.append(sidecar)
        if preserve:
            retained = Path(tempfile.mkdtemp(prefix=".failed-candidate-", dir=data))
            for file in preserve:
                os.replace(file, retained / file.name)
        for target, staged_file in staged.items():
            os.replace(staged_file, target)
        for name, expected in entries.items():
            check(targets[name], expected)
        for parent in {data, *(p.parent for p in staged)}:
            fd = os.open(parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
