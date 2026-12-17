"""Read-only classification of the 16 December 2026 legacy transfer ledger.

Use a verified, immutable detached database, the two private evidence directories
and a read-only media mount. The caller must compare the returned downloads
with a fresh, independently checked client generation and file list. Keep the
result private. No group proves the original submitter or authorizes import,
tagging, removal, retry, clearing a hold or changing a tracker obligation.
"""
from collections import Counter, defaultdict
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import stat


def _require(condition, reason):
    if not condition:
        raise ValueError(reason)


def _digest(value):
    raw = json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(raw.encode()).hexdigest()


def load_inputs(ownership_dir, label_dir):
    """Load the previous review, metainfo, audit and last client plan by digest."""
    def read(folder, name, sha):
        p = Path(folder) / name
        _require(p.resolve(strict=True) == p and p.is_file(), "unexpected input path")
        raw = p.read_bytes()
        _require(hashlib.sha256(raw).hexdigest() == sha, "private evidence changed")
        return json.loads(raw)

    return dict(
        review=read(ownership_dir, "review.json",
                    "93c1d49bfed39cf99fd0f4431198921cfa6a5b641a21d0e75c2f5cef0a3c555d"),
        pieces=read(ownership_dir, "piece-evidence.json",
                    "20a8f5ccb64d3f63de6def5539425f797451894895c511d0fb41ef9fbcda443a"),
        proofs=read(label_dir, "matches.json",
                    "f614500f2b26b92faffda8121fb97ffb20a6978f8250f961e50a533ce72b43a2"),
        qplan=read(label_dir, "qbit4.json",
                   "f39b8824d356abca594814da32f40a04bc29475ea195567046584f95fc17d73b"),
    )


def _index(rows, key):
    result = {}
    for row in rows:
        k = row[key]
        _require(k and k not in result, "missing or duplicate key")
        result[k] = row
    return result


def _stamp(root, path):
    """Match name and descriptor without reading contents, following no links."""
    p = Path(path)
    _require(path.startswith(("/data/Downloads/", "/data/Library/")) and str(p) == path
             and ".." not in p.parts and "\\" not in path, "unsafe path")
    disk = root / p.relative_to("/data")
    _require(disk.resolve(strict=True) == disk and stat.S_ISREG(disk.lstat().st_mode),
             "indirect or non-file path")

    def fields(s):
        _require(stat.S_ISREG(s.st_mode), "expected regular file")
        return dict(path=path, dev=s.st_dev, ino=s.st_ino, size=s.st_size, nlink=s.st_nlink,
                    ctime_ns=s.st_ctime_ns, mtime_ns=s.st_mtime_ns)

    fd = os.open(disk, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    try:
        observed = fields(os.fstat(fd))
        _require(disk.resolve(strict=True) == disk and fields(disk.lstat()) == observed,
                 "file changed while reading")
        return observed
    finally:
        os.close(fd)


def _aliases(cur, root, held):
    aliases = defaultdict(dict)
    for row in cur.execute("""
        SELECT path, dev, ino, nlink, size_bytes, lower(source_transfer_hash) AS hash
        FROM inode_index WHERE source_transfer_hash IS NOT NULL ORDER BY path"""):
        h = row["hash"]
        if h not in held:
            continue
        s = _stamp(root, row["path"])
        _require((s["dev"], s["ino"], s["size"], s["nlink"]) ==
                 (row["dev"], row["ino"], row["size_bytes"], row["nlink"]),
                 "indexed alias changed")
        _require(row["path"] not in aliases[h], "duplicate alias")
        aliases[h][row["path"]] = s
    return aliases


def _slot(cur, h, b, f, downloads, previous, pieces, proofs, aliases, total):
    """A historic selection can still name a retained seed after supersession."""
    meta = previous["records"]
    _require(len(meta) == 1 and all(f[k] == meta[0][k] for k in
             ("binding_id", "media_file_id", "catalog_node_id")), "historic slot changed")
    m = cur.execute("""
        SELECT m.*, md.node_ids_json FROM media_files m JOIN media_file_details md
          ON md.media_file_id=m.id WHERE m.id=?""", (f["media_file_id"],)).fetchone()
    _require(m and m["catalog_item_id"] == b["catalog_item_id"], "catalog target changed")
    matches = [x for x in downloads if x["path"].endswith("/" + f["relative_path"]) and
               (x["dev"], x["ino"], x["size"]) == (f["dev"], f["ino"], f["size_bytes"])]
    _require(len(matches) == 1, "download identity changed")
    s = matches[0]
    identity = ((m["dev"], m["ino"], m["size_bytes"]) == (s["dev"], s["ino"], s["size"])
                and (m["source_info_hash"] or "").lower() == h)
    status = ("superseded" if m["superseded"] else
              "active_metadata_match" if identity else "media_identity_conflict")
    _require(status == previous["classification"], "historic file association changed")
    issues = set()
    if status != "active_metadata_match":
        issues.add(status)
    if not Path(m["path"]).is_relative_to(b["root_path"]):
        issues.add("outside_catalog_root")
    library = aliases.get(m["path"])
    if not library or library != dict(s, path=m["path"]):
        issues.add("library_link_mismatch")
    if s["nlink"] != 2:
        issues.add("nonexclusive_links")
    node = f["catalog_node_id"]
    if b["kind"] == "tv":
        if not node:
            issues.add("missing_episode")
        elif (node not in json.loads(b["node_ids_json"]) or
              json.loads(m["node_ids_json"]) != [node] or not cur.execute("""
                SELECT 1 FROM catalog_nodes WHERE id=? AND catalog_item_id=?
                  AND node_kind='episode'""", (node, b["catalog_item_id"])).fetchone()):
            issues.add("episode_conflict")
    elif node or json.loads(m["node_ids_json"]) or json.loads(b["node_ids_json"]):
        issues.add("unexpected_movie_node")
    # The old media worker assigned 0.5 to mappings without an episode node,
    # including movies. Only exact file, target and manifest checks count here.
    _require(f["match_source"] == "metainfo_slot", "unexpected slot provenance")
    proof = proofs.get(m["path"])
    if not (proof and proof["mid"] == m["id"] and proof["owner"] == b["catalog_item_id"]
            and proof["kind"] == b["kind"] and proof["root"] == b["root_path"]
            and all(proof[k] == s[k] for k in ("dev", "ino", "size", "ctime_ns", "mtime_ns"))):
        issues.add("no_matching_checksum")
    candidates = pieces.get(m["id"], {}).get("current", [])
    if not (len(candidates) == 1 and candidates[0]["complete"] and
            (candidates[0]["hash"], candidates[0]["index"], candidates[0]["path"],
             candidates[0]["file_size"], candidates[0]["torrent_size"]) ==
            (h, f["file_index"], s["path"], s["size"], total)):
        issues.add("no_matching_manifest")
    return dict(s, index=f["file_index"], media_file_id=m["id"], catalog_node_id=node,
                issues=sorted(issues), target_sha256=_digest([dict(m), proof, candidates]))


def _history(cur, h, b, old, total):
    """Keep tracker reports independent of the metainfo byte count and type."""
    grabs = [dict(r) for r in cur.execute("""
        SELECT * FROM grab_history WHERE info_hash=? COLLATE NOCASE AND outcome='snatched'""", (h,))]
    reports = [dict(r) for r in cur.execute("""
        SELECT * FROM tracker_snatches WHERE info_hash=? COLLATE NOCASE""", (h,))]
    _require(len(grabs) == int(old["grab_history"]) and len(reports) == int(old["tracker_receipt"]),
             "historical receipt count changed")
    warnings = []
    if grabs:
        _require(all(grabs[0][k] == b[k] for k in ("catalog_item_id", "release_title", "indexer_id")),
                 "different grab target")
    if reports:
        t = reports[0]
        _require(t["release_title"] == b["release_title"] and not t["satisfied"]
                 and t["tracker_domain"] and t["torrent_id"], "tracker receipt changed")
        if total != t["size_bytes"]:
            warnings.append("tracker_size_differs")
        if b["kind"] == "movie" and t["release_kind"].lower() != "movie":
            warnings.append("tracker_kind_differs")
    return warnings, _digest([grabs, reports])


def _ledger(cur, old, slots):
    rows = [dict(r) for r in cur.execute("""
        SELECT b.*,c.kind,c.root_path FROM transfer_bindings b
        JOIN transfer_resolution_holds r ON r.source='binding' AND r.row_key=b.id
        JOIN catalog_items c ON c.id=b.catalog_item_id ORDER BY b.info_hash""")]
    held = _index(rows, "info_hash")
    _require(held.keys() == old.keys(), "different held transfers")
    expected = {("binding", row["binding_id"]) for row in old.values()}
    expected.update(("slot", k) for k in slots)
    _require(expected == {tuple(r) for r in cur.execute(
        "SELECT source,row_key FROM transfer_resolution_holds")}, "different resolution holds")
    for table in ("torrent_attempts", "torrent_attempts_v41"):
        _require(not any(h.lower() in held for h, in cur.execute(
            f"SELECT info_hash FROM {table}")), "another attempt exists")
    _require(not cur.execute("""
        SELECT 1 FROM transfer_bindings b JOIN transfer_bindings t
          ON b.info_hash=t.info_hash COLLATE NOCASE AND b.id<>t.id
        JOIN transfer_resolution_holds r ON r.source='binding' AND r.row_key=b.id""").fetchone(),
        "multiple bindings")
    return held


def verify_groups(db, *, review, pieces, proofs, qplan, root="/data"):
    """Return private per-hash comparison records. No client calls or writes.

    Supply **load_inputs(...) and the checked snapshot from verified_backfill.frozen.
    Fail the entire comparison on changed evidence or a missing held record.
    """
    cur = db.cursor()
    cur.row_factory = sqlite3.Row
    db_path = cur.execute("PRAGMA database_list").fetchone()["file"]
    root = Path(root)
    _require(db_path and cur.execute("PRAGMA query_only").fetchone()[0] == 1 and
             os.statvfs(db_path).f_flag & os.ST_RDONLY and root.resolve(strict=True) == root
             and os.statvfs(root).f_flag & os.ST_RDONLY, "expected read-only detached inputs")
    old = _index(review["bindings"], "info_hash")
    previous = _index(review["slots"], "row_key")
    held = _ledger(cur, old, previous)
    manifest = _index(pieces["items"], "id")
    inventory = _index(qplan["rows"], "info_hash")
    aliases = _aliases(cur, root, held)
    result = {}
    for h, b in held.items():
        prior = old[h]
        evidence = prior["evidence"]
        visible = prior["match"] == "single_content_match"
        _require(re.fullmatch("[0-9a-f]{40}", h) and not b["attempt_id"] and
                 b["hnr_protected"] and not b["blocklisted"] and b["kind"] in ("movie", "tv")
                 and prior["binding_id"] == b["id"] and prior["catalog_item_id"] == b["catalog_item_id"]
                 and b["state"] == prior["state"], "binding drift")
        _require((visible and prior["client_instances"] == ["qbittorrent"]
                  and inventory[h]["reason"] == "resolution_hold" and evidence["client_seeding"])
                 or (prior["match"] == "absent_from_inventory" and h not in inventory),
                 "client history disagrees")
        original = cur.execute("SELECT * FROM transfer_bindings_v41 WHERE id=?", (b["id"],)).fetchone()
        _require(original and all(v == b[k] or (k == "state" and v == "ready_to_import"
                 and b[k] == "held") for k, v in dict(original).items()), "binding changed since migration")
        downloads = [s for path, s in aliases[h].items() if path.startswith("/data/Downloads/")]
        _require(downloads, "no surviving download alias")
        files = [dict(r) for r in cur.execute("""
            SELECT * FROM transfer_file_bindings WHERE info_hash=? COLLATE NOCASE
            ORDER BY file_index""", (h,))]
        _require(prior["slot_count"] == len(files) and all(
            f["file_index"] == i and f["info_hash"] == h and f["binding_id"] == b["id"]
            and f["catalog_item_id"] == b["catalog_item_id"] for i, f in enumerate(files)),
            "incomplete or mismatched slots")
        total = sum(s["size"] for s in downloads)
        mapped = [_slot(cur, h, b, f, downloads, previous[h + ":" + str(i)], manifest,
                        proofs, aliases[h], total) for i, f in enumerate(files)]
        if files:
            _require(len(files) == len(downloads) == len({s["path"] for s in mapped}) and
                     evidence["slot_total_matches"], "incomplete file set")
        reasons = {reason for s in mapped for reason in s["issues"]}
        if not visible:
            reasons.add("absent_from_client")
        if not files:
            reasons.add("missing_file_selection")
        if not evidence["grab_history"] or not evidence["tracker_receipt"]:
            reasons.add("missing_history")
        if visible and not evidence["within_two_seconds"]:
            reasons.add("client_time_mismatch")
        if b["state"] != "seeding":
            reasons.add("legacy_state_held")
        if files and set(json.loads(b["node_ids_json"])) != {
                f["catalog_node_id"] for f in files if f["catalog_node_id"]}:
            reasons.add("target_set_mismatch")
        warnings, history = _history(cur, h, b, evidence, total)
        group = ("absent" if not visible else "no_slots" if not files else
                 "slot_review" if reasons or len(files) != 1 else "single_match")
        row = dict(group=group, binding_id=b["id"], catalog_item_id=b["catalog_item_id"],
                   kind=b["kind"], slot_count=len(files), slots=mapped, downloads=downloads,
                   reasons=sorted(reasons), warnings=warnings, hnr_protected=True,
                   original_acceptance_proven=False, history_sha256=history)
        row["evidence_sha256"] = _digest([h, b, files, prior, aliases[h], row])
        result[h] = row
    _require(Counter(r["group"] for r in result.values()) ==
             {"single_match": 13, "slot_review": 32, "no_slots": 8, "absent": 4}
             and len(previous) == sum(r["slot_count"] for r in result.values()) == 341,
             "reviewed population changed")
    return result
