"""Propose TV metadata corrections on a trusted, detached Monarr snapshot.

The result is private evidence. It confers no permission to import, claim, stop,
move, or remove a download. Before using it, compare the complete plan with
the reviewed digest, the current client inventory (including absent hashes),
the actual file identities and the independent payload verification records.
In particular an indexed path is never evidence of live ownership.
"""

import json
import re
import sqlite3
from datetime import datetime
from pathlib import PurePosixPath


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def single(rows, reason):
    require(len(rows) == 1, reason)
    return rows[0]


def identity(row):
    stamp = [row[f] for f in ("dev", "ino", "size_bytes")]
    require(all(type(v) is int and v > 0 for v in stamp), "invalid file identity")
    return stamp


def number(name):
    # This review only covers unambiguous, single-episode filenames.
    tokens = re.findall(r"(?i)(?<![a-z0-9])s([0-9]{1,3})e([0-9]{1,4})(?![a-z0-9])", name)
    s, e = single(tokens, "ambiguous episode token")
    require(int(e) > 0 and not re.search(r"(?i)s\d+e\d+(?:[ ._+-]*e|\s*[-+]\s*)\d", name),
            "ambiguous episode range")
    return int(s), int(e)


def under(path, root):
    p = PurePosixPath(path)
    return (p.is_absolute() and str(p) == path and ".." not in p.parts
            and p != PurePosixPath(root) and p.is_relative_to(root))


def imported(row):
    value = datetime.fromisoformat(row["imported_at"].replace("Z", "+00:00"))
    require(value.tzinfo is not None, "ambiguous import time")
    return value


def plan(db: sqlite3.Connection) -> dict:
    """Read only. Return deterministic proposals, refusing inconsistent witnesses."""
    def rows(sql, *args):
        cursor = db.execute(sql, args)
        fields = [d[0] for d in cursor.description]
        return [dict(r) if hasattr(r, "keys") else dict(zip(fields, r)) for r in cursor]

    def one(sql, *args):
        return single(rows(sql, *args), "missing or non-unique record")

    def original(record, sql, *args):
        before = one(sql, *args)
        require(all(record[k] == v for k, v in before.items()), "legacy metadata changed")

    def owner(info_hash, item, episode):
        require(re.fullmatch("[0-9a-f]{40}", info_hash), "invalid source hash")
        b = one("SELECT * FROM transfer_bindings WHERE info_hash=? COLLATE NOCASE", info_hash)
        original(b, "SELECT * FROM transfer_bindings_v41 WHERE id=?", b["id"])
        one("SELECT 1 FROM transfer_resolution_holds WHERE source='binding' AND row_key=?", b["id"])
        require(b["info_hash"] == info_hash and b["catalog_item_id"] == item
                and b["hnr_protected"] == 1 and b["state"] == "seeding"
                and b["blocklisted"] == 0 and b["attempt_id"] == "", "binding no longer protected")
        require(not rows("""SELECT 1 FROM torrent_attempts WHERE info_hash=?1 COLLATE NOCASE
            UNION ALL SELECT 1 FROM torrent_attempts_v41 WHERE info_hash=?1 COLLATE NOCASE""",
                         info_hash), "competing attempt")
        targets = json.loads(b["node_ids_json"])
        require(isinstance(targets, list) and len(targets) == len(set(targets))
                and episode in targets, "episode outside original scope")
        g = one("SELECT * FROM grab_history WHERE info_hash=? COLLATE NOCASE", info_hash)
        tracker = one("SELECT * FROM tracker_snatches WHERE info_hash=? COLLATE NOCASE", info_hash)
        require(g["outcome"] == "snatched" and g["catalog_item_id"] == item
                and g["indexer_id"] == b["indexer_id"] and g["node_id"] in targets
                and g["release_title"] == b["release_title"] == tracker["release_title"]
                and tracker["satisfied"] == 0, "grab or seeding evidence changed")
        return b

    def episode(item, coordinate):
        return one("""SELECT n.id, p.index_number AS parent_season FROM catalog_nodes n
            LEFT JOIN catalog_nodes p ON p.id=n.parent_node_id AND p.node_kind='season'
                AND p.catalog_item_id=n.catalog_item_id
            WHERE n.catalog_item_id=? AND n.node_kind='episode'
              AND n.index_number=? AND n.secondary_index=?""", item, *coordinate)

    def aliases(row, info_hash, library_path=None):
        names = rows("SELECT * FROM inode_index WHERE dev=? AND ino=?", *identity(row)[:2])
        count = 2 if library_path else 1
        require(len(names) == count and all(
            x["source_transfer_hash"] == info_hash and x["nlink"] == count
            and identity(x) == identity(row) for x in names), "changed alias set")
        if library_path:
            require(under(library_path, "/data/Library")
                    and any(x["path"] == library_path for x in names), "missing library link")
        return single([x["path"] for x in names if under(x["path"], "/data/Downloads")],
                      "missing or ambiguous download link")

    def media(mid):
        return one("""SELECT m.*, f.node_ids_json, c.root_path FROM media_files m
            JOIN media_file_details f ON f.media_file_id=m.id
            JOIN catalog_items c ON c.id=m.catalog_item_id AND c.kind='tv' WHERE m.id=?""", mid)

    def witness(m):
        item, path, h = m["catalog_item_id"], m["path"], m["source_info_hash"]
        name = PurePosixPath(path).name
        coordinate = number(name)
        ep = episode(item, coordinate)
        require(ep["parent_season"] == coordinate[0] and json.loads(m["node_ids_json"]) == [ep["id"]],
                "media and catalog disagree")
        download = aliases(m, h, path)
        require(PurePosixPath(download).name == name, "download and library titles differ")
        root = m["root_path"]
        require(under(root, "/data/Library"), "invalid series root")
        return dict(node_id=ep["id"], season=coordinate[0], episode=coordinate[1],
                    library_path=path, download_path=download, identity=identity(m),
                    catalog_root=root, outside_owner_root=not under(path, root),
                    source_info_hash=h, imported_at=m["imported_at"])

    def active_id(item, node_id):
        return one("""SELECT m.id FROM media_files m JOIN media_file_details f
            ON f.media_file_id=m.id, json_each(f.node_ids_json) n
            WHERE m.catalog_item_id=? AND m.superseded=0 AND n.value=?""", item, node_id)["id"]

    corrections = []
    for s in rows("""SELECT s.* FROM transfer_file_bindings s JOIN transfer_resolution_holds h
            ON h.source='slot' AND h.row_key=s.info_hash||':'||s.file_index
            JOIN media_files m ON m.id=s.media_file_id AND m.superseded=0
            JOIN catalog_items c ON c.id=m.catalog_item_id AND c.kind='tv'
            JOIN media_file_details f ON f.media_file_id=m.id
            WHERE s.catalog_node_id IS NULL OR NOT EXISTS (
                SELECT 1 FROM json_each(f.node_ids_json) n WHERE n.value=s.catalog_node_id)
               OR s.info_hash IS NOT m.source_info_hash OR s.dev IS NOT m.dev
               OR s.ino IS NOT m.ino OR s.size_bytes IS NOT m.size_bytes
            ORDER BY s.info_hash, s.file_index, s.binding_id"""):
        h, idx, mid = s["info_hash"], s["file_index"], s["media_file_id"]
        original(s, "SELECT * FROM transfer_file_bindings_v41 WHERE info_hash=? AND file_index=?", h, idx)
        m = media(mid)
        item, old = m["catalog_item_id"], s["catalog_node_id"]
        evidence = witness(m)
        new = evidence["node_id"]
        b = owner(h, item, new)
        require(s["catalog_item_id"] == item and s["binding_id"] == b["id"] and idx >= 0
                and s["match_source"] == "metainfo_slot" and s["imported_at"]
                and s["relative_path"] == PurePosixPath(m["path"]).name
                and active_id(item, new) == mid, "ambiguous slot")
        source = one("""SELECT * FROM transfer_file_bindings
            WHERE info_hash=? AND media_file_id=?""", m["source_info_hash"], mid)
        require(identity(source) == identity(m) and source["catalog_item_id"] == item
                and source["relative_path"] == s["relative_path"], "incorrect source slot")
        evidence.update(source_binding_id=source["binding_id"], source_file_index=source["file_index"],
                        slot_identity=identity(s))
        if h != m["source_info_hash"]:
            # Detach only the stale publication reference. Keep its episode,
            # download inode, slot, historical binding and every tracker duty.
            require(old == new and json.loads(b["node_ids_json"]) == [new]
                    and source["catalog_node_id"] is None and identity(s)[:2] != identity(m)[:2]
                    and s["size_bytes"] == m["size_bytes"] and not rows(
                        "SELECT 1 FROM media_files WHERE dev=? AND ino=?", s["dev"], s["ino"]),
                    "ambiguous duplicate publication")
            download = aliases(s, h)
            require(PurePosixPath(download).name == s["relative_path"], "wrong alternate file")
            evidence.update(source_download_path=evidence["download_path"], download_path=download)
            kind = "redundant_transfer"
        elif old is None:
            kind = "missing_node"
        else:
            reverse = (evidence["episode"], evidence["season"])
            swapped = episode(item, reverse)
            require(swapped["id"] == old and swapped["parent_season"] == reverse[0]
                    and old not in json.loads(b["node_ids_json"]), "unexpected prior target")
            kind = "transpose"
        corrections.append(dict(kind=kind, binding_id=b["id"], info_hash=h, file_index=idx,
                                catalog_item_id=item, old_node_id=old, new_node_id=new,
                                old_media_file_id=mid, evidence=evidence,
                                new_media_file_id=mid if h == m["source_info_hash"] else None))

    # Losing the source hold must not leave a standalone disassociation.
    for alternate in (x for x in corrections if x["kind"] == "redundant_transfer"):
        source = alternate["evidence"]
        single([x for x in corrections
                if x["kind"] == "missing_node"
                and x["info_hash"] == source["source_info_hash"]
                and x["binding_id"] == source["source_binding_id"]
                and x["file_index"] == source["source_file_index"]
                and x["new_media_file_id"] == alternate["old_media_file_id"]
                and x["new_node_id"] == alternate["new_node_id"]], "missing paired correction")

    # The absence of a slot does not prove that a download was retired.
    superseded = []
    for row in rows("""SELECT m.id FROM transfer_bindings b JOIN transfer_resolution_holds h
            ON h.source='binding' AND h.row_key=b.id
            JOIN media_files m ON m.source_info_hash=b.info_hash AND m.superseded=1
            JOIN catalog_items c ON c.id=m.catalog_item_id AND c.kind='tv'
            WHERE NOT EXISTS(SELECT 1 FROM transfer_file_bindings s WHERE s.info_hash=b.info_hash)
            ORDER BY b.info_hash"""):
        m = media(row["id"])
        old = witness(m)
        h, item, ep = m["source_info_hash"], m["catalog_item_id"], old["node_id"]
        b = owner(h, item, ep)
        require(json.loads(b["node_ids_json"]) == [ep]
                and one("SELECT id FROM media_files WHERE source_info_hash=?", h)["id"] == m["id"]
                and not rows("SELECT 1 FROM transfer_file_bindings_v41 WHERE info_hash=?", h),
                "ambiguous original download")
        current = media(active_id(item, ep))
        new = witness(current)
        rh = current["source_info_hash"]
        rb = owner(rh, item, ep)
        require(ep == new["node_id"] and h != rh and identity(m)[:2] != identity(current)[:2]
                and m["path"] != current["path"]
                and imported(m) < imported(current),
                "not a distinct later replacement")
        superseded.append(dict(binding_id=b["id"], info_hash=h, catalog_item_id=item,
                               node_id=ep, media_file_id=m["id"], replacement_info_hash=rh,
                               replacement_binding_id=rb["id"], replacement_media_file_id=current["id"],
                               evidence=dict(original=old, replacement=new)))
    return dict(version=1, corrections=corrections, superseded=superseded)
