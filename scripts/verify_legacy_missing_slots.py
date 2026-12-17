"""Review missing selections on the protected, detached December ledger.

Supply the retained client review and a read-only, checksum-checked database.
Output is private provenance evidence only. Compare a new client inventory and
generation before using it. Never treat a proposal as an accepted submission,
an instruction to import, permission to prune, or proof of tracker satisfaction.
"""
import hashlib
import json
from pathlib import Path
import sqlite3

import verify_legacy_episodes as episodes
import verify_legacy_groups as groups

from verify_legacy_episodes import require, single


def _idle(cur, h, item, mid):
    # Only inactive subtitle requests and recorded dry-run results are expected.
    for kind, state, preview, owner, expiry in cur.execute("""
        SELECT job_kind,status,dry_run,lease_owner,lease_expires_at FROM postprocess_jobs
        WHERE media_file_id=? OR (catalog_item_id=? AND media_file_id IS NULL)""", (mid, item)):
        require(owner is None and expiry is None and (kind, state, preview) in {
            ("subtitle_fetch", "blocked", 0), ("subtitle_fetch", "planned", 1),
            ("integrity_check", "healthy", 1), ("transcode", "planned_copy_on_write", 1),
        }, "pending work on file")
    require(not cur.execute("""
        SELECT 1 FROM release_reservations WHERE info_hash=?1 COLLATE NOCASE AND ended_at IS NULL
        UNION ALL SELECT 1 FROM transfer_recovery WHERE info_hash=?1 COLLATE NOCASE
        UNION ALL SELECT 1 FROM crossseed_records WHERE source_info_hash=?1 COLLATE NOCASE
            OR candidate_info_hash=?1 COLLATE NOCASE
        UNION ALL SELECT 1 FROM torrent_repair_intents WHERE catalog_item_id=?2 OR failed_info_hash=?1 COLLATE NOCASE
        UNION ALL SELECT 1 FROM video_repair_intents WHERE catalog_item_id=?2 OR failed_info_hash=?1 COLLATE NOCASE
        UNION ALL SELECT 1 FROM blocklist_entries WHERE catalog_item_id=?2 OR info_hash=?1 COLLATE NOCASE
        UNION ALL SELECT 1 FROM release_blocklist WHERE catalog_item_id=?2 OR info_hash=?1 COLLATE NOCASE
        UNION ALL SELECT 1 FROM import_effects WHERE catalog_item_id=?2 OR media_file_id=?3
        UNION ALL SELECT 1 FROM retention_queue WHERE catalog_item_id=?2""", (h, item, mid)).fetchone(),
        "related transfer or library work")


def _proposal(cur, h, held, live, media, proofs, manifests, replacements, root):
    def one(sql, *args):
        return single(cur.execute(sql, args).fetchall(), "missing or ambiguous witness")

    m = single(media, "multiple publication targets")
    mid, item, bid = m["id"], held["catalog_item_id"], held["binding_id"]
    b = one("SELECT * FROM transfer_bindings WHERE id=?", bid)
    node = single(json.loads(b["node_ids_json"]), "ambiguous binding target")
    require(node and m["catalog_item_id"] == item and m["source_info_hash"] == h
            and not m["superseded"] and json.loads(m["node_ids_json"]) == [node]
            and b["state"] == "seeding" and b["hnr_protected"] == 1
            and not b["blocklisted"] and not b["attempt_id"], "target changed")
    active = one("""SELECT m.id FROM media_files m JOIN media_file_details f ON m.id=f.media_file_id,
        json_each(f.node_ids_json) n WHERE m.catalog_item_id=? AND n.value=? AND m.superseded=0""",
                 item, node)
    require(active["id"] == mid, "another active version")
    others = [r[0] for r in cur.execute("""SELECT b.info_hash FROM transfer_bindings b,
        json_each(b.node_ids_json) n WHERE b.catalog_item_id=? AND n.value=? AND b.id<>?""",
                                      (item, node, bid))]
    # An absent earlier download can share the target only when the prior
    # independent review identified this exact later edition as its replacement.
    expected = [r["info_hash"] for r in replacements if r["replacement_info_hash"] == h
                and r["replacement_media_file_id"] == mid and r["node_id"] == node
                and r["replacement_binding_id"] == bid and r["catalog_item_id"] == item]
    require(others == expected and len(others) <= 1, "another binding targets this episode")
    g = one("SELECT * FROM grab_history WHERE info_hash=? COLLATE NOCASE", h)
    t = one("SELECT * FROM tracker_snatches WHERE info_hash=? COLLATE NOCASE", h)
    require(g["outcome"] == "snatched" and g["node_id"] == node and g["catalog_item_id"] == item
            and g["indexer_id"] == b["indexer_id"] and not t["satisfied"]
            and g["release_title"] == b["release_title"] == t["release_title"]
            and t["size_bytes"] == m["size_bytes"], "historical witnesses disagree")

    path = m["path"]
    src = single(held["downloads"], "multiple downloads")
    download = src["path"]
    require(m["original_file_path"] == download and Path(path).name == Path(download).name
            and episodes.under(path, m["root_path"]), "original path mismatch")
    coord = episodes.number(Path(download).name)
    target = one("""SELECT n.id,p.index_number FROM catalog_nodes n JOIN catalog_nodes p
        ON n.parent_node_id=p.id AND p.node_kind='season' AND n.catalog_item_id=p.catalog_item_id
        WHERE n.catalog_item_id=? AND n.node_kind='episode' AND n.index_number=?
          AND n.secondary_index=?""", item, *coord)
    require(episodes.number(g["release_title"]) == coord and target["id"] == node
            and target["index_number"] == coord[0], "episode coordinates disagree")
    require(episodes.imported({"imported_at": b["created_at"]}) <= episodes.imported(m)
            <= episodes.imported({"imported_at": b["updated_at"]}), "import chronology changed")
    dev, ino, size = episodes.identity(m)
    require((dev, ino, size) == (src["dev"], src["ino"], src["size"]) and src["nlink"] == 2
            and groups._stamp(root, path) == dict(src, path=path)
            and groups._stamp(root, download) == src, "physical identity mismatch")
    require(one("SELECT id FROM media_files WHERE dev=? AND ino=?", dev, ino)["id"] == mid,
            "multiple catalog associations")
    for table in ("transfer_file_bindings", "transfer_file_bindings_v41"):
        require(not cur.execute(f"""SELECT 1 FROM {table} WHERE info_hash=? COLLATE NOCASE
            OR media_file_id=? OR catalog_node_id=? OR (dev=? AND ino=?)""",
            (h, mid, node, dev, ino)).fetchone(), "existing or competing selection")
    proof = proofs[path]
    require(proof["mid"] == mid and proof["owner"] == item and proof["root"] == m["root_path"]
            and proof["kind"] == "tv" and all(proof[k] == src[k] for k in
            ("dev", "ino", "size", "ctime_ns", "mtime_ns")), "checksum receipt mismatch")
    manifest = single(manifests[mid]["current"], "ambiguous metainfo")
    require(manifest["complete"] and manifest["hash"] == h and manifest["index"] == 0
            and manifest["path"] == download and manifest["file_size"] == manifest["torrent_size"] == size
            and live["files"] == [[0, download, dev, ino, size, src["ctime_ns"], src["mtime_ns"], 2]],
            "live and historical files disagree")
    _idle(cur, h, item, mid)
    return dict(info_hash=h, binding_id=bid, catalog_item_id=item, catalog_node_id=node,
                media_file_id=mid, file_index=0, relative_path=Path(download).name, size_bytes=size,
                dev=dev, ino=ino, imported_at=m["imported_at"], generation=live["generation"],
                library_path=path, download_path=download, ctime_ns=src["ctime_ns"],
                mtime_ns=src["mtime_ns"], sha256=proof["sha256"])


def plan(db, retained, *, ownership_dir="/ownership", label_dir="/out", root="/data"):
    """Review on the unchanged pre-adoption snapshot. No database or file mutations."""
    raw = json.dumps(retained, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
    require(hashlib.sha256(raw).hexdigest() ==
            "08f6c5976e71dbaba95bb6a932dcb80345374271ea94880b08cfb1edb5db9a97",
            "retained review changed")
    inputs = groups.load_inputs(ownership_dir, label_dir)
    rows = groups.verify_groups(db, root=root, **inputs)
    require(rows == retained["held"] and episodes.plan(db) == retained["episodes"],
            "detached or filesystem evidence changed")
    manifests = groups._index(inputs["pieces"]["items"], "id")
    cur = db.cursor()
    cur.row_factory = sqlite3.Row
    proposals, unresolved = [], []
    for h, held in sorted(rows.items()):
        if held["group"] != "no_slots":
            continue
        live = retained["observations"][h]
        require(held["kind"] == "tv" and live["generation"] and live["info_hash"] == h
                and live["binding_id"] == held["binding_id"] and
                live["catalog_item_id"] == held["catalog_item_id"], "different client target")
        media = cur.execute("""SELECT m.*,f.node_ids_json,f.original_file_path,c.root_path
            FROM media_files m JOIN media_file_details f ON f.media_file_id=m.id
            JOIN catalog_items c ON c.id=m.catalog_item_id
            WHERE m.source_info_hash=? COLLATE NOCASE""", (h,)).fetchall()
        if not media or len(live["files"]) != 1:
            unresolved.append(dict(info_hash=h, binding_id=held["binding_id"],
                                   files=len(live["files"]),
                                   reason="no_linked_media" if not media else "episode_pack"))
            continue
        proposals.append(_proposal(cur, h, held, live, media, inputs["proofs"], manifests,
                                   retained["episodes"]["superseded"], Path(root)))
    require(len(proposals) == 5 and sorted(r["files"] for r in unresolved) == [1, 1, 13],
            "missing-slot population changed")
    return dict(proposals=proposals, unresolved=unresolved)
