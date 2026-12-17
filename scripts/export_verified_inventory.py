#!/usr/bin/env python3
"""Export an offline reconciliation as a display-only Monarr badge inventory.

Run with read-only mounts of the frozen catalog and completed audit databases.
All arguments are SHA-256 pins except --guid (the reference snapshot GUID).
No access to the media tree or running service is needed. Redirect stdout
to a new private file, then compare its digest with the one on stderr.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import struct
import sys


def frozen(name, pin):
    path = Path(name)
    if not (os.statvfs(path).f_flag & os.ST_RDONLY and path.is_file()
            and path.resolve() == path and all(not os.path.lexists(name + s)
                                              for s in ("-wal", "-shm", "-journal"))):
        raise ValueError("expected a frozen read-only database")
    with path.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != pin:
            raise ValueError("wrong database digest")
    db = sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)
    db.execute("pragma query_only=on")
    db.execute("pragma temp_store=memory")
    return db


def main():
    if not __debug__:
        raise SystemExit("assertions must be enabled")
    p = argparse.ArgumentParser(description=__doc__)
    for field in ("catalog", "primary", "guid"):
        p.add_argument("--" + field, required=True)
    for field in ("supplemental", "historical", "inventory", "candidates"):
        p.add_argument("--" + field)
    args = p.parse_args()
    catalog = frozen("/input/monarr.db", args.catalog)
    primary = frozen("/ledger/results.db", args.primary)
    assert primary.execute("select catalog,guid from source").fetchall() == [(args.catalog, args.guid)]
    rows = catalog.execute("""select f.id, f.catalog_item_id, c.root_path, f.path, f.dev, f.ino, f.size_bytes
        from media_files f join catalog_items c on c.id=f.catalog_item_id
        where f.superseded=0 and c.kind in ('movie','tv')""")
    files = {row[0]: row[1:] for row in rows}
    seen, paths, hashes, records = set(), set(), {}, {}

    def add(mid, digest, stamp):
        owner, root, path, dev, ino, size = files[mid]
        assert mid not in seen and path not in paths and len(digest) == 32 and any(digest)
        assert min(dev, ino, size) > 0 and list(stamp[:3]) == [dev, ino, size]
        assert hashes.setdefault((dev, ino), digest) == digest
        assert Path(root).is_absolute() and Path(path).is_relative_to(root)
        assert '..' not in Path(path).parts and str(Path(path)) == path
        c, m = stamp[3:]
        assert c > 0 and c % 10**9
        fields = (mid, owner, root, path, f"{dev}:{ino}:{size}")
        assert all(v and "\0" not in v for v in fields)
        key = hashlib.sha256(b"".join(v.encode() + b"\0" for v in fields)).digest()
        assert key not in records
        records[key] = struct.pack(">32sqq32s", key, c, m, digest)
        seen.add(mid)
        paths.add(path)

    for mid, digest, stamp, *record in primary.execute("""
            select c.id,c.sha256,c.live_stamp,p.owner,p.root,p.path,p.dev,p.ino,p.size
            from checks c join plan p on c.seq=p.seq and c.id=p.id
            where c.result='matched' and p.size=c.size and c.reference_stamp is not null"""):
        assert tuple(record) == files[mid]
        add(mid, digest, json.loads(stamp))
    assert len(records) == primary.execute("select count(*) from checks where result='matched'").fetchone()[0]
    for name, pin, extra in (("/extra/supplemental.db", args.supplemental, ()),
                             ("/arrstate/arr.db", args.historical, (args.candidates,))):
        if not pin:
            continue
        db = frozen(name, pin)
        assert args.inventory and all(extra)
        assert db.execute("select * from source").fetchall() == [(args.catalog, args.inventory, args.guid, *extra)]
        held = {i for i, in db.execute("select media_file_id from holds")}
        for mid, digest, dev, ino, size, c, m, token, verified in db.execute("""
                select media_file_id,sha256,dev,ino,size_bytes,ctime_ns,mtime_ns,stat_token,verified_at
                from verified"""):
            assert mid not in held and verified > 0
            assert token == ":".join(map(str, (dev, ino, size, *divmod(c, 10**9), *divmod(m, 10**9))))
            add(mid, digest, (dev, ino, size, c, m))
    output = b"".join(records[k] for k in sorted(records))
    assert 0 < len(output) <= 32 * 1024 * 1024
    sys.stdout.buffer.write(output)
    sys.stdout.buffer.flush()
    print(len(records), "paths", len(hashes), "physical files", hashlib.sha256(output).hexdigest(), file=sys.stderr)


if __name__ == "__main__":
    main()
