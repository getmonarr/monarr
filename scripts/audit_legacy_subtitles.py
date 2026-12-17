#!/usr/bin/env python3
"""Classify legacy subtitle fetches in a detached Monarr database.

Use only a quiescent, checkpointed copy. Never pass a running daemon's database.
The report contains review candidates only. No media bytes, current permissions,
provider availability, or successful subtitle installations are verified here.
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
from pathlib import Path


MISSING_PROOF = "media file revision unavailable before processing"
VIDEO = {"tv", "series", "show", "shows", "movie", "movies", "film", "films"}
PRIVATE = {"adult", "xxx", "whisparr"}
IDENTIFIER = re.compile(r"[A-Za-z0-9_.:-]{1,256}")


def parse(raw, expected):
    try:
        parsed = json.loads(raw)
    except (ValueError, TypeError, RecursionError):
        return None
    return parsed if isinstance(parsed, expected) else None


def identifier(value):
    return isinstance(value, str) and IDENTIFIER.fullmatch(value) is not None


def restricted_scope(db):
    # Include superseded files and restricted catalog roots with no files.
    roots, paths, inodes, owners = set(), set(), set(), set()
    for owner, kind, root, path, dev, ino in db.execute("""
        SELECT c.id,c.kind,c.root_path,f.path,f.dev,f.ino
        FROM catalog_items c LEFT JOIN media_files f ON f.catalog_item_id=c.id
    """):
        if str(kind).strip().lower() not in PRIVATE:
            continue
        owners.add(owner)
        if root and root.strip():
            roots.add(root.rstrip("/\\"))
        if path:
            paths.add(path)
        if dev and ino:
            inodes.add((dev, ino))

    def restricted(row):
        if row["catalog_item_id"] in owners or row["owner"] in owners:
            return True
        if (row["dev"], row["ino"]) in inodes:
            return True
        for path in (row["path"], row["root_path"]):
            if not isinstance(path, str):
                continue
            if path in paths or path in roots:
                return True
            if any(part.strip().lower() in PRIVATE for part in re.split(r"[/\\]", path)):
                return True
            if any(path[:m.start()] in roots for m in re.finditer(r"[/\\]", path)):
                return True
        return False

    return restricted


def episode_key(row, episodes):
    nodes = parse(row["node_ids_json"], list)
    if not nodes or not all(identifier(n) and (row["owner"], n) in episodes for n in nodes):
        return None
    if len(set(nodes)) != len(nodes):
        return None
    return row["owner"], tuple(sorted(nodes))


def eligible_path(row):
    path, root = row["path"], row["root_path"]
    if not all(isinstance(p, str) and p.startswith("/") and "\x00" not in p
               and "\\" not in p and os.path.normpath(p) == p.rstrip("/") for p in (path, root)):
        return "invalid_path"
    if not all(isinstance(row[k], int) and row[k] > 0 for k in ("dev", "ino", "size_bytes")):
        return "missing_file_identity"
    if not path.startswith(root.rstrip("/") + "/"):
        return "catalog_root_review"
    return None


def replacement_index(db, restricted):
    # A matching set of owned episodes is a lead, never an authorization to rebind.
    episodes = {tuple(row) for row in db.execute(
        "SELECT catalog_item_id,id FROM catalog_nodes WHERE node_kind='episode'"
    )}
    candidates = defaultdict(list)
    for row in db.execute("""
        SELECT f.id,f.catalog_item_id,f.catalog_item_id AS owner,f.path,f.dev,f.ino,
               f.size_bytes,c.kind,c.root_path,d.node_ids_json
        FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
        JOIN media_file_details d ON d.media_file_id=f.id WHERE f.superseded=0
    """):
        key = episode_key(row, episodes)
        if key and not restricted(row) and identifier(row["id"]) and str(row["kind"]).lower() in VIDEO:
            candidates[key].append(row["id"])
    return episodes, candidates


def classify(row, detail, evidence, held):
    job, media, owner = row["id"], row["media_file_id"], row["catalog_item_id"]
    if not identifier(media) or not row["file_exists"]:
        return "missing_target"
    if not identifier(owner) or row["kind"] is None or owner != row["owner"]:
        return "missing_or_conflicting_owner"
    if str(row["kind"]).strip().lower() not in VIDEO:
        return "unsupported_catalog"
    if row["module_id"] != "subtitles" or job != f"bazarr:fetch:{media}":
        return "other_job"
    if row["dry_run"] != 0 or row["lease_owner"] is not None or row["lease_expires_at"] is not None:
        return "dry_run_or_lease"
    if row["superseded"] == 1:
        return "superseded"
    if row["superseded"] != 0:
        return "file_identity_hold"
    issue = eligible_path(row)
    if issue:
        return issue
    if row["last_error"] != MISSING_PROOF:
        return "other_block_reason"
    if held is None or media in held:
        return "publication_review"
    if detail is None or set(detail) - {
        "file_name", "episode_code", "season", "episode", "missing_slots",
        "missing_languages", "file_revision", "media_fingerprint", "upgrade_slots",
    }:
        return "payload_review"
    if evidence != "recorded":
        return evidence
    fingerprint = detail.get("media_fingerprint")
    if not isinstance(fingerprint, dict) or not detail.get("file_revision"):
        return "needs_fresh_scan"
    if (any(fingerprint.get(k) != row[k] for k in ("dev", "ino", "size_bytes"))
            or fingerprint.get("sha256") != row["sha256"].hex()):
        return "fingerprint_conflict"
    return "needs_live_verification"


def audit(db):
    db.execute("PRAGMA query_only=ON")
    db.execute("PRAGMA trusted_schema=OFF")
    db.execute("PRAGMA temp_store=MEMORY")
    if db.execute("PRAGMA quick_check(1)").fetchall() != [("ok",)]:
        raise ValueError("integrity")
    restricted = restricted_scope(db)
    db.row_factory = sqlite3.Row
    episodes, candidates = replacement_index(db, restricted)
    held = set()
    for (raw,) in db.execute("SELECT value_json FROM kv_settings WHERE key GLOB 'publication.subtitle.v1.*'"):
        receipt = parse(raw, dict)
        if not receipt or not identifier(receipt.get("media_file_id")):
            held = None
            break
        if receipt.get("state") != "committed":
            held.add(receipt["media_file_id"])
    states, reasons, evidence_counts, previous = Counter(), Counter(), Counter(), Counter()
    records = []
    for row in db.execute("""
        SELECT j.id,j.module_id,j.catalog_item_id,j.media_file_id,j.status,j.dry_run,
               j.lease_owner,j.lease_expires_at,j.last_error,j.detail_json,j.result_json,
               f.id IS NOT NULL AS file_exists,f.catalog_item_id AS owner,
               f.dev,f.ino,f.size_bytes,f.path,f.superseded,c.kind,c.root_path,
               d.node_ids_json,r.sha256,r.stat_token
        FROM postprocess_jobs j LEFT JOIN media_files f ON f.id=j.media_file_id
        LEFT JOIN catalog_items c ON c.id=f.catalog_item_id
        LEFT JOIN media_file_details d ON d.media_file_id=f.id
        LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
        WHERE j.job_kind='subtitle_fetch' ORDER BY j.id
    """):
        status = row["status"]
        states[status if status in {"blocked", "planned", "queued", "retry_wait", "running",
                                    "succeeded", "dead_letter", "cancelled"} else "unknown"] += 1
        if status != "blocked":
            if status == "succeeded":
                result = parse(row["result_json"], dict) or {}
                previous["skipped" if result.get("skipped") else
                         "errors" if result.get("errors") else
                         "reported_acquisition" if result.get("acquired") else "no_acquisition"] += 1
            continue
        if restricted(row):
            reasons["restricted"] += 1
            continue
        sha = row["sha256"]
        evidence = ("missing_revision" if sha is None else "recorded"
                    if isinstance(sha, bytes) and len(sha) == 32 and row["stat_token"]
                    else "invalid_revision")
        evidence_counts[evidence] += 1
        detail = parse(row["detail_json"], dict)
        reason = classify(row, detail, evidence, held)
        reasons[reason] += 1
        entry = {"disposition": reason, "revision": evidence}
        for key in ("id", "catalog_item_id", "media_file_id"):
            if identifier(row[key]):
                entry[key] = row[key]
        if reason == "superseded":
            matches = candidates.get(episode_key(row, episodes), [])
            entry["episode_candidates"] = len(matches)
            if len(matches) == 1:
                entry["candidate_media_file_id"] = matches[0]
        records.append(entry)
    summary = {
        "fetch_status": states, "previous_results": previous,
        "blocked_dispositions": reasons, "blocked_revision_records": evidence_counts,
        "superseded_with_unique_episode_candidate": sum("candidate_media_file_id" in r for r in records),
        "restricted_details_omitted": reasons["restricted"],
    }
    return {"summary": summary, "blocked": records}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("database", type=Path, help="Detached, checkpointed SQLite copy")
    parser.add_argument("--report", type=Path, help="New private JSON file in a private directory")
    args = parser.parse_args()
    path = args.database
    if path.is_symlink() or not path.is_file() or any(
        os.path.lexists(str(path) + suffix) for suffix in ("-wal", "-shm", "-journal", ".cli.sock")
    ):
        raise ValueError("not a standalone copy")
    before = path.stat()
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        report = audit(db)
    after = path.stat()
    if (not os.path.samestat(before, after) or before.st_mtime_ns != after.st_mtime_ns
            or before.st_size != after.st_size):
        raise ValueError("snapshot changed")
    if args.report:
        parent = args.report.parent
        if parent.is_symlink() or stat.S_IMODE(parent.stat().st_mode) & 0o077:
            raise ValueError("private directory required")
        fd = os.open(args.report, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            json.dump(report, output, separators=(",", ":"), sort_keys=True)
            output.write("\n")
    print(json.dumps(report["summary"], sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (OSError, sqlite3.Error, ValueError, TypeError):
        sys.exit("Subtitle audit failed. Check the detached input, schema and private output location.")
