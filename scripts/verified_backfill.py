"""One-time, explicitly approved metadata labels. No catalog or video writes.

Run in an isolated operator environment with a registered immutable snapshot,
the approved audit and public storage mounted read-only. Inputs and journals
are private. No proof from a filename, client label or transfer completion.
"""
import collections
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import stat
import struct
import time
import urllib.error
import urllib.parse
import urllib.request


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def fingerprint(data):
    return hashlib.sha256(data).hexdigest()


def load_pinned(path, pin):
    raw = Path(path).read_bytes()
    require(fingerprint(raw) == pin, "input changed")
    return json.loads(raw)


def save_private(path, data):
    raw = json.dumps(data, separators=(",", ":"), sort_keys=True).encode()
    with open(path, "xb", opener=lambda p, f: os.open(p, f | os.O_NOFOLLOW, 0o600)) as f:
        f.write(raw)
        f.flush()
        os.fsync(f.fileno())
    return fingerprint(raw)


def frozen(path, pin):
    p = Path(path)
    require(p.is_absolute() and p.resolve() == p and p.is_file()
            and os.statvfs(p).f_flag & os.ST_RDONLY
            and all(not os.path.lexists(path + s) for s in ("-wal", "-shm", "-journal")),
            "expected a detached, read-only registered database")
    with p.open("rb") as src:
        require(hashlib.file_digest(src, "sha256").hexdigest() == pin, "wrong snapshot")
    db = sqlite3.connect(p.as_uri() + "?mode=ro&immutable=1", uri=True)
    db.execute("pragma query_only=on")
    db.execute("pragma temp_store=memory")
    return db


def current(path, proof):
    """Recheck path and open descriptor stamps without reading video bytes."""
    p = Path(path)
    expected = tuple(proof[k] for k in ("dev", "ino", "size", "ctime_ns", "mtime_ns"))

    def matches(s):
        return stat.S_ISREG(s.st_mode) and (
            s.st_dev, s.st_ino, s.st_size, s.st_ctime_ns, s.st_mtime_ns) == expected

    try:
        if (not path.startswith("/data/Library/") or str(p) != path or p.resolve(strict=True) != p
                or not p.is_relative_to(proof["root"]) or not matches(p.lstat())):
            return False
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            return matches(os.fstat(fd)) and matches(p.lstat()) and p.resolve(strict=True) == p
        finally:
            os.close(fd)
    except (OSError, RuntimeError, ValueError):
        return False


def inventory(db, data, pin):
    require(fingerprint(data) == pin and 0 < len(data) <= 32 * 1024**2
            and len(data) % 80 == 0, "wrong audit")
    index = {k: (c, m, sha) for k, c, m, sha in struct.iter_unpack(">32sqq32s", data)}
    require(len(index) * 80 == len(data), "duplicate entry")
    qualified, excluded, inodes = {}, {}, {}
    for row in db.execute("""
            SELECT f.id, f.catalog_item_id, c.root_path, f.path, f.dev, f.ino, f.size_bytes,
                   c.kind, r.sha256, r.stat_token
            FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
            LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
            WHERE f.superseded=0 AND c.kind IN ('movie','tv')"""):
        mid, owner, root, path, dev, ino, size, kind, revision, token = row
        fields = mid, owner, root, path, f"{dev}:{ino}:{size}"
        if not all(fields):
            continue
        key = hashlib.sha256(b"".join(x.encode() + b"\0" for x in fields)).digest()
        if key not in index:
            continue
        c, m, sha = index.pop(key)
        require(path not in qualified and path not in excluded and min(dev, ino, size, c) > 0
                and c % 10**9 and any(sha) and inodes.setdefault((dev, ino), sha) == sha,
                "identity collision")
        proof = dict(mid=mid, owner=owner, root=root, dev=dev, ino=ino, size=size, kind=kind,
                     ctime_ns=c, mtime_ns=m, sha256=sha.hex())
        stamp = ":".join(map(str, (dev, ino, size, *divmod(c, 10**9), *divmod(m, 10**9))))
        if revision is not None and (revision != sha or token != stamp):
            excluded[path] = "native_conflict"
        elif not current(path, proof):
            excluded[path] = "changed_or_unavailable"
        else:
            qualified[path] = proof
    excluded.update({k.hex(): "catalog_changed" for k in index})
    require(len(qualified) + len(excluded) == len(data)//80, "unaccounted path")
    return qualified, excluded


class LocalOnly(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        raise RuntimeError("unexpected redirect")


class Monarr:
    def __init__(self, origin, build):
        self.origin, self.build = origin, build
        self.client = urllib.request.build_opener(urllib.request.ProxyHandler({}), LocalOnly)
        self.cache = {}

    def get(self, path):
        # Only idempotent reads may be retried. Honor the server's budget
        # even when several different endpoints share a single limiter.
        for attempt in range(5):
            try:
                with self.client.open(self.origin + "/api/v1/" + path, timeout=30) as r:
                    require(r.status == 200, "read failed")
                    return json.load(r)
            except urllib.error.HTTPError as err:
                delay = err.headers.get("Retry-After", "")
                err.close()
                if err.code != 429 or attempt == 4 or not delay.isdecimal() or int(delay) > 120:
                    raise
                time.sleep(max(int(delay), 2**attempt) + 0.2)

    def check(self):
        s = self.get("status")
        require(s["git_sha"] == self.build and s["running_modules"] == 18
                and not s["runtime_mutations_locked"] and not s["unconfirmed_torrent_submissions"],
                "server state changed")
        z = self.get("transition/status")
        require(z["phase"] == "idle" and z["writer_fence"] is None, "transition busy")

    def live(self, path, proof, ttl=30):
        owner, kind = proof["owner"], proof["kind"]
        at, rows = self.cache.get((owner, kind), (-1, {}))
        if at < 0 or time.monotonic() - at >= ttl:
            data = self.get("library/" + urllib.parse.quote(owner, safe="") + "/files?domain=" + kind)
            rows = collections.Counter((x["path"], x["size"]) for x in data
                                       if x.get("monarrVerified") is True)
            self.cache[owner, kind] = time.monotonic(), rows
        return rows.get((path, proof["size"])) == 1 and current(path, proof)

    def screen(self, proofs, excluded):
        self.check()
        ok = {}
        for path, proof in sorted(proofs.items(), key=lambda item: item[1]["owner"]):
            if self.live(path, proof):
                ok[path] = proof
            else:
                excluded[path] = "no_current_monarr_proof"
        self.check()
        return ok
