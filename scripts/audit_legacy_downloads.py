#!/usr/bin/env python3
"""Compare a detached Monarr backup with one complete qBittorrent inventory.

Pass the merged monarr_transfers_list JSON object (total and transfers) on
stdin, scoped to qBittorrent. Absence means absent from the supplied inventory
only. A content match cannot establish who submitted a download. No client,
tracker, live database or media access is needed. Only --review writes a file.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import sqlite3
import stat
import sys
from collections import Counter, defaultdict
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path


def detached(path: Path) -> os.stat_result:
    parent = path.parent.resolve()
    # Reject live data on any NAS pool, including through a symlinked parent.
    if (
        path.is_symlink()
        or parent == Path("/var/lib/monarr").resolve()
        or any(part.startswith(".") and part.endswith("-private") for part in parent.parts)
    ):
        raise ValueError("expected a detached copy")
    st = path.stat()
    if not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
        raise ValueError("expected a regular file with one link")
    for suffix in ("-wal", "-shm", "-journal", ".cli.sock"):
        if os.path.lexists(str(path) + suffix):
            raise ValueError("database sidecar present")
    return st


def inventory(doc: dict) -> dict:
    rows = doc["transfers"]
    if not isinstance(rows, list) or type(doc["total"]) is not int or len(rows) != doc["total"]:
        raise ValueError("inventory incomplete")
    index = defaultdict(list)
    seen = set()
    for t in rows:
        key = (t["instance_id"].casefold(), t["id"])
        if (key in seen or not all(s.strip() for s in key) or t["backend"] != "qbittorrent"
                or not re.fullmatch(r"[0-9a-fA-F]{40}(?:[0-9a-fA-F]{24})?", t["info_hash"])
                or not isinstance(t["tags"], list) or not all(isinstance(x, str) for x in t["tags"])
                or type(t["total_bytes"]) is not int or t["total_bytes"] < 0):
            raise ValueError("invalid or duplicate client entry")
        seen.add(key)
        index[t["info_hash"].lower()].append(t)
    return index


def nearby(a: str, b: str) -> bool:
    if not a or not b:
        return False
    start, end = (datetime.fromisoformat(s.replace("Z", "+00:00")) for s in (a, b))
    return bool(start.tzinfo and end.tzinfo and abs((end - start).total_seconds()) <= 2)


def audit(db: sqlite3.Connection, clients: dict) -> dict:
    counts = Counter()
    bindings, slots = [], []
    parents = db.execute("""
        SELECT h.row_key, b.id, b.info_hash, b.created_at, b.state, b.attempt_id,
               b.hnr_protected, b.catalog_item_id,
               (SELECT count(*) FROM transfer_file_bindings f WHERE f.binding_id=b.id) AS n,
               (SELECT sum(size_bytes) FROM transfer_file_bindings f WHERE f.binding_id=b.id) AS bytes,
               EXISTS(SELECT 1 FROM grab_history g WHERE g.info_hash=b.info_hash COLLATE NOCASE
                     AND g.catalog_item_id=b.catalog_item_id AND g.indexer_id=b.indexer_id
                     AND g.release_title=b.release_title AND g.outcome='snatched') AS grabbed,
               EXISTS(SELECT 1 FROM tracker_snatches s
                      WHERE s.info_hash=b.info_hash COLLATE NOCASE) AS snatched
        FROM transfer_resolution_holds h LEFT JOIN transfer_bindings b ON h.row_key=b.id
        WHERE h.source='binding' ORDER BY h.row_key""")
    for b in parents:
        h = (b["info_hash"] or "").lower()
        matches = clients.get(h, [])
        t = matches[0] if len(matches) == 1 else None
        marker = "monarr-" + (b["attempt_id"] or b["id"] or "")
        flags = {
            "no_attempt_id": not b["attempt_id"],
            "no_file_slots": not b["n"],
            "grab_history": bool(b["grabbed"]),
            "tracker_receipt": bool(b["snatched"]),
            "seed_protection": bool(b["hnr_protected"]),
            "client_seeding": bool(t and t["state"] == "seeding"),
            "within_two_seconds": bool(t and nearby(b["created_at"], t.get("added_at"))),
            "slot_total_matches": bool(t and b["n"] and t["total_bytes"] == b["bytes"]),
            "expected_marker": bool(t and marker in t["tags"]),
            "any_monarr_marker": bool(t and any(tag.startswith("monarr-") for tag in t["tags"])),
        }
        if not b["id"]:
            match = "orphan_hold"
        elif not matches:
            match = "absent_from_inventory"
        elif not t:
            match = "multiple_client_matches"
        else:
            match = "single_content_match"
        counts[match] += 1
        counts.update(flags)
        bindings.append(dict(binding_id=b["row_key"], info_hash=h, state=b["state"],
                             catalog_item_id=b["catalog_item_id"], slot_count=b["n"],
                             match=match, client_instances=[x["instance_id"] for x in matches],
                             evidence=flags))

    # Different generations can share a hash and index. Keep one decision per
    # hold and do not silently pick one of several matching bindings.
    groups = defaultdict(list)
    for f in db.execute("""
        SELECT h.row_key, f.file_index, f.binding_id, f.media_file_id,
               f.catalog_node_id, f.info_hash, m.id, m.superseded,
               b.info_hash=f.info_hash COLLATE NOCASE AND b.catalog_item_id=f.catalog_item_id AS parent_ok,
               f.size_bytes=m.size_bytes AND f.dev=m.dev AND f.ino=m.ino
                 AND f.info_hash=m.source_info_hash COLLATE NOCASE
                 AND f.catalog_item_id=m.catalog_item_id AS identity_ok,
               n.catalog_item_id=f.catalog_item_id AS node_ok,
               r.media_file_id IS NOT NULL AS revision_present
        FROM transfer_resolution_holds h
        LEFT JOIN transfer_file_bindings f ON (f.info_hash || ':' || f.file_index)=h.row_key
        LEFT JOIN transfer_bindings b ON b.id=f.binding_id
        LEFT JOIN media_files m ON m.id=f.media_file_id
        LEFT JOIN catalog_nodes n ON n.id=f.catalog_node_id
        LEFT JOIN media_file_revisions r ON r.media_file_id=f.media_file_id
        WHERE h.source='slot' ORDER BY h.row_key"""):
        groups[f["row_key"]].append(f)
    classes = Counter()
    for key, group in groups.items():
        f = group[0]
        if len(group) != 1:
            kind = "ambiguous_slot"
        elif f["file_index"] is None or not f["parent_ok"]:
            kind = "missing_or_conflicting_parent"
        elif not f["id"]:
            kind = "missing_media_row"
        elif f["superseded"]:
            kind = "superseded" if f["superseded"] == 1 else "identity_hold"
        elif not f["identity_ok"]:
            kind = "media_identity_conflict"
        elif f["catalog_node_id"] and not f["node_ok"]:
            kind = "node_conflict"
        else:
            kind = "active_metadata_match"
        classes[kind] += 1
        slots.append(dict(row_key=key, classification=kind, records=[
            {k: row[k] for k in ("binding_id", "media_file_id", "catalog_node_id",
                                 "identity_ok", "node_ok", "revision_present")} for row in group]))
    summary = dict(binding_holds=len(bindings), slot_holds=len(slots), binding_evidence=counts,
                   slot_classifications=classes, missing_node=sum(
                       len(g) == 1 and not g[0]["catalog_node_id"] for g in groups.values()),
                   inventory_rows=sum(map(len, clients.values())))
    return dict(summary=summary, bindings=bindings, slots=slots,
                audited_at=datetime.now(timezone.utc).isoformat(),
                scope="Detached evidence only. No ownership decisions or changes.")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--detached-db", required=True, type=Path)
    parser.add_argument("--review", type=Path, help="new private JSON file in a private directory")
    args = parser.parse_args()
    path = args.detached_db.absolute()
    before = detached(path)
    clients = inventory(json.load(sys.stdin))
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        db.row_factory = sqlite3.Row
        db.execute("PRAGMA query_only=ON")
        db.execute("PRAGMA temp_store=MEMORY")
        db.execute("PRAGMA trusted_schema=OFF")
        result = audit(db, clients)
    after = detached(path)
    if not os.path.samestat(before, after) or before.st_ctime_ns != after.st_ctime_ns:
        raise ValueError("input changed")
    if args.review:
        parent = args.review.parent
        if parent.is_symlink() or parent.stat().st_mode & 0o077 or parent.stat().st_uid != os.getuid():
            raise ValueError("unsafe output directory")
        fd = os.open(args.review, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        with os.fdopen(fd, "w") as out:
            json.dump(result, out, sort_keys=True)
            out.write("\n")
    print(json.dumps(result["summary"], sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (AttributeError, KeyError, OSError, TypeError, ValueError, sqlite3.Error):
        sys.exit("Audit failed. Check the detached snapshot, complete inventory and private output path.")
